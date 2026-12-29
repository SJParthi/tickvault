//! Dhan detailed instrument-master CSV — parse + the NSE-constituent ISIN join.
//!
//! Rebuilt 2026-08-11 under the operator's dated Q3 reversal
//! (`websocket-connection-scope-lock.md`, "2026-08-11 (SAME DAY, THIRD QUOTE)").
//! The chain this replaces was deleted on 2026-07-13; this module is NOT a
//! restoration of it — it implements the two contracts that survived the
//! deletion and were never amended:
//!
//! * **§18** (`daily-universe-scope-expansion-2026-05-27.md`) — downloader
//!   hardening. Lives in the caller; this module is pure and takes `&str`.
//! * **§31.1** — the constituent → `security_id` mapping. Implemented here
//!   verbatim: ISIN primary, symbol cross-check, O(1) map build, fail-closed
//!   tolerance, I-P1-11 dedup, role tagging.
//!
//! # Why this file is pure
//!
//! Every function here takes text and returns data. No I/O, no clock, no
//! network. That is what makes the exhaustive malformed-input table in the
//! tests possible at all — each hostile CSV is three lines of fixture, not a
//! mock server. The download lives in the caller so this stays testable.
//!
//! # Complexity
//!
//! Parse is O(rows) with a single pass — inherently O(n) because it must look
//! at every row, and honestly labelled as such rather than called O(1). It is
//! NOT allocation-light: each retained row costs one `MasterRow` plus five
//! owned `String`s, and the tokenizer allocates a `String` per FIELD of every
//! line it visits (~26 per row on the real master, discarded for the columns
//! we do not keep). At ~150,000 rows that is millions of short-lived
//! allocations — acceptable only because this is COLD PATH.
//!
//! The JOIN, which is the part that runs per constituent, is **O(1) average
//! per lookup** against a `HashMap` built once: `build_isin_index` is
//! O(master rows) — every probe, including the ambiguity check, is a hash
//! lookup — then each constituent is a single hash lookup. Constituent count
//! is ~37,000 across all 49 index lists (a stock appears once per index it
//! belongs to; there is deliberately no cross-index dedup — membership per
//! index IS the product), not the ~750 of any single list.
//!
//! Cold path throughout: once per trading day, at boot or on the daily rider,
//! never on the tick path.

use std::collections::HashMap;

use tickvault_common::types::ExchangeSegment;

/// What kind of instrument a master row describes (`INSTRUMENT` column).
///
/// An enum rather than the raw `String` deliberately: the master is ~150,000
/// rows and every row would otherwise carry a heap allocation for one of nine
/// fixed words. It is also the difference between a typo comparing false
/// forever and a typo failing to compile.
///
/// [`Other`](Self::Other) is the catch-all — currency derivatives and anything
/// Dhan adds later. Per `annexure-enums.md` an unknown code must never panic;
/// it lands here and is simply not selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InstrumentClass {
    /// `INDEX` — an index value. Not tradeable, has no order book.
    Index,
    /// `EQUITY` — cash equity.
    Equity,
    /// `FUTIDX` — index future.
    IndexFuture,
    /// `FUTSTK` — stock future.
    StockFuture,
    /// `OPTIDX` — index option.
    IndexOption,
    /// `OPTSTK` — stock option.
    StockOption,
    /// `FUTCOM` — commodity future (MCX).
    CommodityFuture,
    /// `OPTFUT` — commodity option on future (MCX).
    CommodityOption,
    /// Anything else, including currency derivatives, which are
    /// out of scope for this product.
    Other,
}

impl InstrumentClass {
    /// Classifies an already-uppercased `INSTRUMENT` value.
    #[must_use]
    pub fn from_master_field(value: &str) -> Self {
        match value {
            "INDEX" => Self::Index,
            "EQUITY" => Self::Equity,
            "FUTIDX" => Self::IndexFuture,
            "FUTSTK" => Self::StockFuture,
            "OPTIDX" => Self::IndexOption,
            "OPTSTK" => Self::StockOption,
            "FUTCOM" => Self::CommodityFuture,
            "OPTFUT" => Self::CommodityOption,
            _ => Self::Other,
        }
    }

    /// True for the option classes (`OPTIDX`, `OPTSTK`, `OPTFUT`) — the only rows carrying a strike.
    #[must_use]
    pub fn is_option(self) -> bool {
        matches!(
            self,
            Self::IndexOption | Self::StockOption | Self::CommodityOption
        )
    }

    /// True for the futures classes (`FUTIDX`, `FUTSTK`, `FUTCOM`).
    #[must_use]
    pub fn is_future(self) -> bool {
        matches!(
            self,
            Self::IndexFuture | Self::StockFuture | Self::CommodityFuture
        )
    }

    /// True for the MCX commodity derivative classes (`FUTCOM`, `OPTFUT`).
    #[must_use]
    pub fn is_commodity(self) -> bool {
        matches!(self, Self::CommodityFuture | Self::CommodityOption)
    }
}

/// Which leg of an option pair a row is (`OPTION_TYPE` column).
///
/// [`None`](Self::None) covers every non-option row, so a futures row can
/// never be mistaken for a call by a comparison that forgot to check the
/// class first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OptionLeg {
    /// `CE`.
    Call,
    /// `PE`.
    Put,
    /// Absent — every non-option row.
    None,
}

impl OptionLeg {
    /// Classifies an already-uppercased `OPTION_TYPE` value.
    #[must_use]
    pub fn from_master_field(value: &str) -> Self {
        match value {
            "CE" => Self::Call,
            "PE" => Self::Put,
            _ => Self::None,
        }
    }
}

/// A row of the Dhan detailed master, reduced to the columns the join needs.
///
/// Deliberately NOT the full 20+ column row: carrying columns nothing reads
/// would triple the memory of a ~150,000-row master for no benefit, and every
/// unused field is a field that can silently go stale.
///
/// # Why the derivative fields are typed and compact
///
/// The five derivative columns (added 2026-08-19 for the contract universe)
/// are `Copy` scalars wherever a scalar will do — a class enum, a `u32` date,
/// an `i64` of paise, a leg enum — and only `underlying_symbol` keeps a
/// `String`, because it is the grouping key and there is no fixed vocabulary
/// for it. Storing the raw strings instead would have added five heap
/// allocations to every one of ~150,000 rows for values that are compared,
/// never printed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MasterRow {
    /// `SECURITY_ID` — the value the whole pipeline exists to resolve.
    pub security_id: u64,
    /// `ISIN` — the join key. Empty for derivatives and indices.
    pub isin: String,
    /// `SYMBOL_NAME` — the cross-check, never the primary key.
    pub symbol_name: String,
    /// `EXCH_ID` — `NSE` / `BSE` / `MCX`.
    pub exch_id: String,
    /// `SEGMENT` — single char: `E` equity, `D` derivative, `I` index,
    /// `C` currency, `M` commodity.
    pub segment: String,
    /// `SERIES` — `EQ` for cash equity. Empty for non-equity rows.
    pub series: String,
    /// `INSTRUMENT` — the instrument class.
    ///
    /// [`InstrumentClass::Other`] when the column is absent from the header,
    /// which is what keeps a header carrying only the six join columns a valid
    /// master: nothing selects `Other`, so an equity-only file behaves exactly
    /// as it did before the derivative columns existed.
    pub class: InstrumentClass,
    /// `SM_EXPIRY_DATE` as `YYYYMMDD`, or `0` when absent.
    ///
    /// A packed integer rather than a date type so that "which expiry is
    /// nearest" is an integer comparison with no parsing, no timezone, and no
    /// dependency. Lexicographic and numeric order coincide for `YYYYMMDD`,
    /// which is the whole reason this packing is the conventional one.
    pub expiry_ymd: u32,
    /// `STRIKE_PRICE` in paise, or `0` when absent.
    ///
    /// Integer paise, never `f64`: strikes are compared for equality and
    /// sorted into a ladder, and `data-integrity.md` bans float equality on
    /// prices. NSE tick sizes bottom out at 5 paise, so ×100 is exact.
    pub strike_paise: i64,
    /// `OPTION_TYPE` — which leg, or [`OptionLeg::None`].
    pub option_leg: OptionLeg,
    /// `UNDERLYING_SYMBOL`, uppercased.
    ///
    /// ⚠ CORRECTED 2026-09-23: this said "Empty for non-derivative rows".
    /// FALSE on the live master — an NSE cash-equity row carries its TICKER
    /// here (`RELIANCE`) while `symbol_name` holds the COMPANY name
    /// (`RELIANCE INDUSTRIES LTD`), verified on prod `instrument_lifecycle`.
    /// A consumer joining a cash-equity row to its derivatives must key on
    /// THIS field; `dhan_universe::fno_underlying_mappings` joined on
    /// `symbol_name` and resolved only the vendor's test rows because of it.
    ///
    /// The grouping key for contract selection. `UNDERLYING_SECURITY_ID` is
    /// deliberately NOT carried: it is an id without its segment, and an id
    /// without its segment is not an instrument identity (I-P1-11). The symbol
    /// is unambiguous within the NSE derivative segment and is what the
    /// selection actually groups on.
    pub underlying_symbol: String,
    /// `LOT_SIZE` — the contract multiplier, or `0` when absent.
    ///
    /// Zero is the ABSENT sentinel and is never a usable divisor. Callers that
    /// normalise by lot size must refuse a zero and say so; defaulting it to 1
    /// would rank that contract by raw units and put it at the top of a board
    /// whose whole purpose is to compare contracts fairly.
    pub lot_size: u32,
}

impl MasterRow {
    /// True when this row is an NSE cash-equity row — the only rows §31.1
    /// admits into the ISIN index.
    ///
    /// # Why all three conditions and not just `SERIES == EQ`
    ///
    /// `EQ` appears as a series on BSE rows too, and `SEGMENT == E` alone
    /// admits every series (`BE`, `SM`, `ST`, …). A constituent resolved to a
    /// BSE row or a trade-to-trade series would be a wrong-instrument
    /// subscription that looks perfectly healthy. All three, or nothing.
    #[must_use]
    pub fn is_nse_cash_equity(&self) -> bool {
        self.exch_id == "NSE" && self.segment == "E" && self.series == "EQ"
    }

    /// NSE cash-equity trading ticker: `underlying_symbol` on Dhan's live
    /// detailed master (where `symbol_name` holds the company name), or
    /// `symbol_name` on minimal fixtures that omit `UNDERLYING_SYMBOL`. O(1).
    #[must_use]
    pub fn nse_equity_ticker(&self) -> &str {
        if self.underlying_symbol.is_empty() {
            self.symbol_name.as_str()
        } else {
            self.underlying_symbol.as_str()
        }
    }
}

/// Why a master CSV was rejected outright.
///
/// Every variant is a REFUSAL of the whole file, never a partial accept. A
/// master we cannot fully trust must not produce a mapping: a partially-parsed
/// master silently drops instruments, and a dropped instrument is a
/// subscription that never happens with nothing to show for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MasterParseError {
    /// The file had no header line at all (empty, or whitespace only).
    Empty,
    /// A column §31.1 requires is absent from the header.
    MissingColumn(&'static str),
    /// More than [`MAX_BAD_ROW_FRACTION`] of data rows failed mandatory-field
    /// parsing. Carries the counts so the operator sees the ratio, not a bare
    /// "rejected".
    TooManyBadRows { bad: usize, total: usize },
    /// The file parsed but yielded fewer rows than any real master can have.
    /// Guards the case where a WAF block page or a truncated transfer parses
    /// "successfully" into near-nothing.
    ImplausiblyFewRows { rows: usize, min: usize },
}

impl std::fmt::Display for MasterParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "master CSV is empty (no header line)"),
            Self::MissingColumn(c) => write!(f, "master CSV is missing required column {c}"),
            Self::TooManyBadRows { bad, total } => write!(
                f,
                "master CSV rejected: {bad} of {total} rows failed mandatory-field parsing, \
                 above the {:.2}% tolerance",
                MAX_BAD_ROW_FRACTION * 100.0
            ),
            Self::ImplausiblyFewRows { rows, min } => write!(
                f,
                "master CSV yielded {rows} rows, below the plausibility floor of {min} — \
                 the transfer was truncated or the body is not a master CSV"
            ),
        }
    }
}

impl std::error::Error for MasterParseError {}

/// Mandatory-field failure tolerance, per the archived §26 contract.
///
/// A handful of corrupt rows in a 150,000-row vendor file is normal and must
/// not take the day down. A systematic parse failure — wrong delimiter, shifted
/// columns, a JSON body — blows past this immediately, which is exactly the
/// discrimination the number buys.
pub const MAX_BAD_ROW_FRACTION: f64 = 0.001;

/// Plausibility floor on retained rows.
///
/// The real detailed master carries well over 100,000 rows. This is set two
/// orders of magnitude below that deliberately: it is a truncation/wrong-body
/// tripwire, not a size assertion, and a floor set near the true size would
/// reject a legitimately shrinking master on a holiday-shortened listing day.
pub const MIN_PLAUSIBLE_MASTER_ROWS: usize = 1_000;

/// Column headers, from `docs/dhan-ref/09-instrument-master.md`.
///
/// Resolved BY NAME at parse time, never by position: the 2026-07-14 live crawl
/// found the upstream doc's column table already drifted from the served file,
/// and 18 extra CO/BO columns exist that the doc's own table omits. A
/// positional parser would have silently read the wrong column.
const COL_SECURITY_ID: &str = "SECURITY_ID";
const COL_ISIN: &str = "ISIN";
const COL_SYMBOL_NAME: &str = "SYMBOL_NAME";
const COL_EXCH_ID: &str = "EXCH_ID";
const COL_SEGMENT: &str = "SEGMENT";
const COL_SERIES: &str = "SERIES";
/// Derivative columns. OPTIONAL, unlike the six above — see [`parse_master_csv`].
const COL_INSTRUMENT: &str = "INSTRUMENT";
const COL_EXPIRY: &str = "SM_EXPIRY_DATE";
const COL_STRIKE: &str = "STRIKE_PRICE";
const COL_OPTION_TYPE: &str = "OPTION_TYPE";
const COL_UNDERLYING_SYMBOL: &str = "UNDERLYING_SYMBOL";
/// `LOT_SIZE` — the contract multiplier (market lot).
///
/// OPTIONAL like the rest of this group, so a header carrying only the six
/// join columns stays a valid master. Dhan serves it
/// (`docs/dhan-ref/09-instrument-master.md`: "LOT_SIZE / SEM_LOT_UNITS — Lot
/// size (trading multiple)"), and until 2026-09-07 this parser resolved every
/// other derivative column and dropped this one.
const COL_LOT_SIZE: &str = "LOT_SIZE";
const COL_MTF_LEVERAGE: &str = "MTF_LEVERAGE";

/// Days in `month` of `year`, Gregorian.
///
/// Local rather than a date dependency: this is the only calendar question the
/// module asks, and the whole file's value is that it is pure and dependency-
/// free enough to test against a table of hostile fixtures.
const fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Packs a `SM_EXPIRY_DATE` value into `YYYYMMDD`, or `0` when unusable.
///
/// Accepts the bare `YYYY-MM-DD` and the `YYYY-MM-DD HH:MM:SS` form, because
/// the vendor has shipped both and a parser that accepts only one silently
/// drops every derivative row on the day they switch. Anything else returns
/// `0`, which reads downstream as "no expiry" and is never selected — a
/// refusal, not a guess at a date.
#[must_use]
pub fn parse_expiry_ymd(value: &str) -> u32 {
    let date = value.trim();
    // Only the leading date part is read; a time suffix is ignored.
    let mut parts = date.split(['-', ' ', 'T']);
    let (Some(y), Some(m), Some(d)) = (parts.next(), parts.next(), parts.next()) else {
        return 0;
    };
    let (Ok(y), Ok(m), Ok(d)) = (
        y.parse::<u32>(),
        m.parse::<u32>(),
        // The day part can carry a time suffix when the separator was not one
        // of the three above; take only leading digits.
        d.trim_start()
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .unwrap_or("")
            .parse::<u32>(),
    ) else {
        return 0;
    };
    // Range-check rather than trust: a garbled row must not produce an expiry
    // that sorts before every real one and captures the "nearest" slot.
    //
    // The day bound is PER MONTH, not a flat 1..=31. A flat bound accepts
    // 2026-02-31, which packs to 20260231 — earlier than every real February
    // expiry and therefore exactly the value that would win the nearest-expiry
    // slot and collapse a chain to one stub row.
    if !(1970..=2999).contains(&y) || !(1..=12).contains(&m) {
        return 0;
    }
    if d < 1 || d > days_in_month(y, m) {
        return 0;
    }
    y * 10_000 + m * 100 + d
}

/// Parses a `STRIKE_PRICE` into integer paise, or `0` when unusable.
///
/// Rounds rather than truncates: `24500.999999` from a vendor float is
/// `2450100` paise, not `2450099`. A non-finite or negative value returns `0`,
/// which is never selected.
#[must_use]
pub fn parse_strike_paise(value: &str) -> i64 {
    let Ok(rupees) = value.trim().parse::<f64>() else {
        return 0;
    };
    if !rupees.is_finite() || rupees <= 0.0 {
        return 0;
    }
    let paise = (rupees * 100.0).round();
    // Above this the `as` cast is implementation-defined; no real strike is
    // anywhere near it, so a value this large is corruption, not a strike.
    if paise > 9_007_199_254_740_991.0 {
        return 0;
    }
    #[allow(clippy::cast_possible_truncation)]
    // APPROVED: bounded above by the check on the line above, and below by the
    // `<= 0.0` guard — the value is a whole number inside i64 range.
    let paise = paise as i64;
    paise
}

/// `LOT_SIZE` as a whole contract multiplier, or `0` when the field is not
/// one.
///
/// # Why this is not `parse::<u32>()`
///
/// Because the vendor does not send an integer. MEASURED against the live
/// `api-scrip-master-detailed.csv` on 2026-09-09: every row's `LOT_SIZE` reads
/// `1.0`, `75.0`, `250.0` — a DECIMAL string, exactly like the sibling
/// `STRIKE_PRICE` column this module already parses through `f64`. A direct
/// `"75.0".parse::<u32>()` is an `Err`, so the integer parse collapsed EVERY
/// contract in the master to the absent sentinel.
///
/// That was not a cosmetic loss. `lot_size` is the denominator of the ranking
/// sort key (`window_lots_milli = delta_units * 1000 / lot_size`), and a leg
/// with no lot size is refused outright by `legs_from_artifact`. So a zero
/// here emptied the contract-to-underlying map, which left `owner_of` with no
/// answer for any tick, which left the volume leaderboard with nothing to
/// observe — and the top-volume ranking produced not one row, all session,
/// with every counter reading healthy. Measured on the box the same day:
/// 115,052 artifact rows, every one `z:0`; 113,746 option legs refused;
/// `mapped_contracts: 0`.
///
/// The unit test that guarded this column passed throughout, because its
/// fixtures were written as `75` and `250`. A fixture that does not carry the
/// vendor's own shape proves nothing about the vendor.
///
/// # Why a fractional lot is refused rather than truncated
///
/// A lot size is a count of units in one contract; `75.5` is not one. Rounding
/// or truncating it would silently mis-scale that contract's rank against
/// every other contract for the life of the artifact, and a wrong lot size is
/// worse than an absent one — absent is refused loudly at the map build, wrong
/// is believed. Only a value whose fraction is exactly zero is a lot size.
#[must_use]
pub fn parse_lot_size(value: &str) -> u32 {
    let trimmed = value.trim();
    // The integer form first, so the common path never touches floating point
    // and a value beyond `u32` is refused rather than rounded into range.
    if let Ok(whole) = trimmed.parse::<u32>() {
        return whole;
    }
    let Ok(units) = trimmed.parse::<f64>() else {
        return 0;
    };
    // Rejects NaN, both infinities, zero and every negative in one test: none
    // of them is a number of units in a contract.
    if !units.is_finite() || units <= 0.0 {
        return 0;
    }
    // `fract()` alone misses a fraction below `f64` resolution:
    // `75.000000000000001` rounds to exactly 75.0. The decimal text decides.
    if units.fract() != 0.0 || !decimal_text_is_whole(trimmed) {
        return 0;
    }
    if units > f64::from(u32::MAX) {
        return 0;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // APPROVED: bounded above by the `u32::MAX` check, below by the `<= 0.0`
    // guard, and whole by the `fract()` check — the cast is exact.
    let units = units as u32;
    units
}

/// Whether a decimal number's TEXT is a whole number, read digit by digit so
/// no `f64` rounding can hide a fraction (`75.000000000000001` is not whole).
///
/// Takes an optional sign, digits with at most one `.`, and an optional
/// `e`/`E` exponent. Text it cannot read as that shape returns `false`.
/// O(text length), no allocation; runs only on the cold CSV build.
// O(1) EXEMPT: begin — one pass over one CSV cell, cold path
fn decimal_text_is_whole(text: &str) -> bool {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (mantissa, exponent) = match unsigned.find(['e', 'E']) {
        Some(at) => (&unsigned[..at], &unsigned[at + 1..]),
        None => (unsigned, "0"),
    };
    let Ok(exponent) = exponent.parse::<i64>() else {
        return false;
    };
    let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if !integer
        .bytes()
        .chain(fraction.bytes())
        .all(|b| b.is_ascii_digit())
    {
        return false;
    }
    // The decimal point sits after `integer.len() + exponent` digits of
    // `integer ++ fraction`; whole means every digit after it is zero.
    let point = i64::try_from(integer.len())
        .unwrap_or(i64::MAX)
        .saturating_add(exponent);
    integer
        .bytes()
        .chain(fraction.bytes())
        .enumerate()
        .all(|(index, digit)| i64::try_from(index).unwrap_or(i64::MAX) < point || digit == b'0')
}
// O(1) EXEMPT: end

/// `numerator / denominator` as an exact `f64`, with no lossy cast.
///
/// # Why this exists instead of `a as f64 / b as f64`
///
/// The direct cast trips `clippy::cast_precision_loss`, and silencing that
/// with an `#[allow]` would be silencing a real warning: `usize` above 2^53
/// genuinely does lose precision. Going through `u32` makes the conversion
/// **lossless by construction** — `f64::from(u32)` is exact for every input —
/// so there is nothing left to allow. A count that does not fit in `u32`
/// (over 4 billion rows) saturates, which biases the ratio toward REJECTING
/// the file: the safe direction for a tolerance gate.
fn ratio(numerator: usize, denominator: usize) -> f64 {
    if denominator == 0 {
        return 0.0;
    }
    let n = f64::from(u32::try_from(numerator).unwrap_or(u32::MAX));
    let d = f64::from(u32::try_from(denominator).unwrap_or(u32::MAX));
    n / d
}

/// Splits one CSV line, honouring double-quoted fields.
///
/// Hand-rolled rather than pulling a CSV crate: a new workspace dependency
/// needs operator approval (CLAUDE.md), and the master's quoting is the simple
/// RFC-4180 subset — quoted fields may contain commas and doubled quotes, and
/// nothing else. A field containing a raw newline would defeat this, which is
/// why [`parse_master_csv`] treats a short row as a bad row rather than
/// attempting recovery: guessing at a continuation is how a parser silently
/// shifts every subsequent column.
///
/// `pub` because the NSE constituent lists need the identical treatment — their
/// `Company Name` column routinely contains a quoted comma, and their
/// `ISIN Code` is the LAST column, so a naive `split(',')` shifts the join key
/// off the end of the row and silently loses the constituent. Exporting the one
/// tokenizer is strictly better than the app crate growing a second, weaker one.
///
/// `out` is CLEARED on entry and reused across calls — pass the same buffer in
/// a parse loop rather than allocating per line.
pub fn split_csv_line(line: &str, out: &mut Vec<String>) {
    out.clear();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' if in_quotes => {
                if chars.peek() == Some(&'"') {
                    // Escaped quote inside a quoted field: "" means one ".
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            }
            '"' => in_quotes = true,
            ',' if !in_quotes => out.push(std::mem::take(&mut field)),
            _ => field.push(ch),
        }
    }
    out.push(field);
}

/// Parses the Dhan detailed master CSV.
///
/// Hardening applied here, each closing a real failure mode:
///
/// * **BOM stripped** — the vendor has served a UTF-8 BOM before; unstripped it
///   corrupts the FIRST header name only, so `EXCH_ID` silently goes missing
///   while every other column resolves.
/// * **CR normalised** — a CRLF file leaves `\r` on the last field of every
///   row, so `SERIES` reads `"EQ\r"` and never equals `"EQ"`. Every equity row
///   would vanish from the index with no error.
/// * **Columns resolved by name** — see the const block above.
/// * **Short rows counted, not padded** — padding invents empty values that
///   parse as legitimate blanks.
/// * **Bad-row tolerance** — a few corrupt rows drop; a systematic failure
///   rejects the file.
/// * **Plausibility floor** — catches a truncated transfer or a WAF page that
///   happens to contain a comma.
///
/// # Errors
///
/// Returns [`MasterParseError`] — every variant rejects the WHOLE file. There
/// is deliberately no partial-success return.
///
/// # Complexity
///
/// O(rows), single pass. Allocation-heavy, not allocation-light: the shared
/// `fields` buffer is reused across lines, but `split_csv_line` pushes an
/// owned `String` per FIELD (~26 on the real master), and each retained row
/// keeps five more. Cold path — see the module header.
pub fn parse_master_csv(csv: &str) -> Result<Vec<MasterRow>, MasterParseError> {
    Ok(parse_detailed_master(csv)?.rows)
}

/// Rows and the optional MTF terms from the same Dhan master response.
#[derive(Debug)]
pub struct DetailedMaster {
    /// The existing instrument universe, including non-equities.
    pub rows: Vec<MasterRow>,
    /// Published multipliers keyed by NSE cash equity security ID. Zero is a
    /// reported zero, 1x is a published term, and an absent ID is unknown.
    // APPROVED: parse_detailed_master filters NSE/E/EQ/EQUITY before every insertion.
    pub mtf_leverage_by_security_id: HashMap<u64, f64>,
    /// Data rows in the file, the skipped ones included.
    pub total_rows: usize,
    /// Rows skipped as unusable (too short, or an unreadable SECURITY_ID).
    /// Under the tolerance they do not refuse the file, so the caller must
    /// say how many there were: each is an instrument never subscribed.
    pub bad_rows: usize,
    /// Data-row numbers (1 = the first row after the header, blank lines not
    /// counted) of the first [`BAD_ROW_SAMPLES`] skipped rows.
    pub bad_row_samples: Vec<usize>,
}

/// Skipped rows named by number in [`DetailedMaster::bad_row_samples`].
pub const BAD_ROW_SAMPLES: usize = 5;

/// Parses the daily master and retains Dhan's MTF_LEVERAGE column for NSE EQ
/// equities in the same pass. A missing optional column leaves the terms empty.
///
/// # Errors
/// Returns the same whole-file errors as [`parse_master_csv`].
pub fn parse_detailed_master(csv: &str) -> Result<DetailedMaster, MasterParseError> {
    let csv = csv.strip_prefix('\u{feff}').unwrap_or(csv);
    let mut lines = csv.lines().filter(|l| !l.trim().is_empty());
    let header = lines.next().ok_or(MasterParseError::Empty)?;

    let mut fields: Vec<String> = Vec::new();
    split_csv_line(header.trim_end_matches('\r'), &mut fields);
    // Header names are UPPERCASED before indexing, exactly as every value is.
    //
    // They were not, and the asymmetry was dangerous in one direction only: a
    // mandatory column arriving as `Security_Id` fails LOUD (`MissingColumn`
    // rejects the file), but an optional one arriving as `Instrument` fails
    // SILENT — every row would classify as `Other`, the whole derivative set
    // would filter to empty, and the result would be indistinguishable from a
    // market with no derivatives. Case-normalising costs nothing and removes
    // the difference.
    let upper: Vec<String> = fields.iter().map(|n| n.trim().to_uppercase()).collect();
    let index: HashMap<&str, usize> = upper
        .iter()
        .enumerate()
        .map(|(i, name)| (name.as_str(), i))
        .collect();

    let col = |name: &'static str| -> Result<usize, MasterParseError> {
        index
            .get(name)
            .copied()
            .ok_or(MasterParseError::MissingColumn(name))
    };
    let (i_sid, i_isin, i_sym, i_exch, i_seg, i_series) = (
        col(COL_SECURITY_ID)?,
        col(COL_ISIN)?,
        col(COL_SYMBOL_NAME)?,
        col(COL_EXCH_ID)?,
        col(COL_SEGMENT)?,
        col(COL_SERIES)?,
    );
    // The five derivative columns are OPTIONAL, and that is deliberate. A
    // header carrying only the six join columns is still a valid master —
    // every existing caller, fixture and test predates these columns, and
    // making them mandatory would have turned a widening into a breaking
    // change. Absent column => the row's derivative fields read as "absent",
    // and nothing selects an absent field.
    let opt_col = |name: &'static str| -> Option<usize> { index.get(name).copied() };
    let i_class = opt_col(COL_INSTRUMENT);
    let i_expiry = opt_col(COL_EXPIRY);
    let i_strike = opt_col(COL_STRIKE);
    let i_leg = opt_col(COL_OPTION_TYPE);
    let i_underlying = opt_col(COL_UNDERLYING_SYMBOL);
    let i_lot = opt_col(COL_LOT_SIZE);
    let i_mtf = opt_col(COL_MTF_LEVERAGE).filter(|_| {
        upper
            .iter()
            .filter(|name| *name == COL_MTF_LEVERAGE)
            .count()
            == 1
    });

    // `widest` bounds the mandatory columns ONLY. An optional column that
    // lands beyond a short row is read as absent for that row, never as a bad
    // row: a truncated trailing field on an equity row must not reject the
    // equity row, which is the only thing the six mandatory columns describe.
    let widest = [i_sid, i_isin, i_sym, i_exch, i_seg, i_series]
        .into_iter()
        .max()
        .unwrap_or(0);

    let mut rows = Vec::new();
    let mut mtf_terms = HashMap::new();
    let mut bad = 0usize;
    let mut bad_row_samples = Vec::new();
    let mut total = 0usize;
    let mut skip = |row: usize| {
        bad += 1;
        if bad_row_samples.len() < BAD_ROW_SAMPLES {
            bad_row_samples.push(row);
        }
    };
    for line in lines {
        total += 1;
        split_csv_line(line.trim_end_matches('\r'), &mut fields);
        if fields.len() <= widest {
            skip(total);
            continue;
        }
        // SECURITY_ID is the one field with no usable default: a row we cannot
        // identify is a row we cannot subscribe, so it is a bad row, never a
        // row with id 0. Instrument 0 is a real subscribable id space.
        let Ok(security_id) = fields[i_sid].trim().parse::<u64>() else {
            skip(total);
            continue;
        };
        let row = MasterRow {
            security_id,
            // Uppercased at parse so every downstream comparison is already
            // case-normalised; ISIN is defined uppercase but vendors drift.
            isin: fields[i_isin].trim().to_uppercase(),
            symbol_name: fields[i_sym].trim().to_uppercase(),
            exch_id: fields[i_exch].trim().to_uppercase(),
            segment: fields[i_seg].trim().to_uppercase(),
            series: fields[i_series].trim().to_uppercase(),
            class: i_class
                .and_then(|i| fields.get(i))
                .map_or(InstrumentClass::Other, |v| {
                    InstrumentClass::from_master_field(&v.trim().to_uppercase())
                }),
            expiry_ymd: i_expiry
                .and_then(|i| fields.get(i))
                .map_or(0, |v| parse_expiry_ymd(v)),
            strike_paise: i_strike
                .and_then(|i| fields.get(i))
                .map_or(0, |v| parse_strike_paise(v)),
            option_leg: i_leg
                .and_then(|i| fields.get(i))
                .map_or(OptionLeg::None, |v| {
                    OptionLeg::from_master_field(&v.trim().to_uppercase())
                }),
            underlying_symbol: i_underlying
                .and_then(|i| fields.get(i))
                .map_or_else(String::new, |v| v.trim().to_uppercase()),
            // Absent, blank, non-numeric, negative and fractional all collapse
            // to the same 0 sentinel: none of them is a lot size, and
            // distinguishing them here would only move the refusal to a caller
            // that has less context about why the row is unusable. The vendor
            // sends this column as a DECIMAL (`75.0`), so the parse goes
            // through `parse_lot_size`, never a bare integer parse.
            lot_size: i_lot
                .and_then(|i| fields.get(i))
                .map_or(0, |v| parse_lot_size(v)),
        };
        if let Some(column) = i_mtf
            && row.class == InstrumentClass::Equity
            && row.is_nse_cash_equity()
            && security_id != 0
            && !row.isin.is_empty()
        {
            let leverage = fields
                .get(column)
                .and_then(|field| parse_mtf_leverage(field));
            // A repeated SID cannot establish a unique equity identity.
            mtf_terms
                .entry(security_id)
                .and_modify(|v| *v = None)
                .or_insert(leverage);
        }
        rows.push(row);
    }

    let bad_fraction = ratio(bad, total);
    if bad_fraction > MAX_BAD_ROW_FRACTION {
        return Err(MasterParseError::TooManyBadRows { bad, total });
    }
    if rows.len() < MIN_PLAUSIBLE_MASTER_ROWS {
        return Err(MasterParseError::ImplausiblyFewRows {
            rows: rows.len(),
            min: MIN_PLAUSIBLE_MASTER_ROWS,
        });
    }
    Ok(DetailedMaster {
        rows,
        mtf_leverage_by_security_id: mtf_terms
            .into_iter()
            .filter_map(|(id, value)| value.map(|v| (id, v)))
            .collect(),
        total_rows: total,
        bad_rows: bad,
        bad_row_samples,
    })
}

fn parse_mtf_leverage(field: &str) -> Option<f64> {
    let decimal = field.trim();
    if !decimal.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let value = decimal.parse::<f64>().ok()?;
    let reported_zero = decimal.bytes().all(|b| b == b'0' || b == b'.');
    (value.is_finite() && (value >= 1.0 || reported_zero)).then_some(value)
}

/// One NSE index constituent, as read from a niftyindices list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Constituent {
    /// The index this row belongs to, e.g. `NIFTY 50`.
    pub index_name: String,
    /// `Symbol` — the cross-check.
    pub symbol: String,
    /// `ISIN Code` — the primary join key. May be empty on a malformed row.
    pub isin: String,
}

/// The ISIN → instrument index. Built once, queried per constituent.
///
/// # Why ambiguity is stored rather than resolved
///
/// One ISIN matching two NSE cash-equity rows is not a tie to break — it means
/// the master disagrees with itself about which `security_id` is that security.
/// Picking either one is a coin flip that subscribes a possibly-wrong
/// instrument and reports success. The pair is EXCLUDED from the index and
/// listed in [`IsinIndex::ambiguous`] so the operator sees the name.
/// # Why `ambiguous` is a set and not a `Vec`
///
/// It is membership-tested inside two per-row loops. As a `Vec` that test is
/// a linear scan, so the build degenerates to Θ(n²) on a master with many
/// colliding ISINs — minutes of CPU on the boot path, with no timeout above
/// it. A `HashSet` makes both loops honestly linear.
/// Whether `isin` is well formed with a valid ISO-6166 check digit (twelve
/// ASCII characters: two uppercase letters first, letters expanded as 10..35,
/// then Luhn double-add-double mod-10). Callers upper-case first. Pure, O(1).
#[must_use]
pub fn isin_check_digit_ok(isin: &str) -> bool {
    let Ok(bytes) = <[u8; 12]>::try_from(isin.as_bytes()) else {
        return false;
    };
    if !bytes[0].is_ascii_uppercase() || !bytes[1].is_ascii_uppercase() {
        return false;
    }
    let check = bytes[11];
    if !check.is_ascii_digit() {
        return false;
    }
    let mut sum = 0_u32;
    let mut double = true;
    let mut add = |digit: u32| {
        let value = if double { digit * 2 } else { digit };
        sum += if value >= 10 { value - 9 } else { value };
        double = !double;
    };
    for &byte in bytes[..11].iter().rev() {
        match byte {
            b'0'..=b'9' => add(u32::from(byte - b'0')),
            b'A'..=b'Z' => {
                let value = u32::from(byte - b'A') + 10;
                add(value % 10);
                add(value / 10);
            }
            _ => return false,
        }
    }
    (10 - sum % 10) % 10 == u32::from(check - b'0')
}

#[derive(Debug, Default)]
pub struct IsinIndex {
    by_isin: HashMap<String, (u64, ExchangeSegment)>,
    /// ISINs seen on more than one NSE cash-equity row, excluded from lookup.
    pub ambiguous: std::collections::HashSet<String>,
    /// Unambiguous NSE `EQ` trading symbol -> `(security_id, NseEquity, master_isin)`
    /// for stock-split ISIN-rollover fallback (when the exchange assigns a new
    /// ISIN in Dhan's master while NSE index CSVs still carry the old ISIN).
    by_symbol: HashMap<String, (u64, ExchangeSegment, String)>,
    /// NSE `EQ` trading symbols seen on conflicting rows, excluded from fallback.
    pub ambiguous_symbols: std::collections::HashSet<String>,
    /// ISINs present on NSE equity (`segment == "E"`) in a non-`EQ` series
    /// (e.g. `BE`, `BZ`, `SM`, `ST`): never cross-matched onto an `EQ` symbol.
    other_series_isins: std::collections::HashSet<String>,
}

impl IsinIndex {
    /// O(1) average lookup by ISIN.
    #[must_use]
    pub fn get(&self, isin: &str) -> Option<(u64, ExchangeSegment)> {
        self.by_isin.get(isin).copied()
    }

    /// O(1) average lookup by normalized NSE `EQ` trading symbol for
    /// `IsinNotInMaster` stock-split fallback. Returns `(security_id, segment,
    /// master_isin)` only when the symbol maps to a single unambiguous NSE `EQ`
    /// row with a non-zero `security_id` and non-empty `master_isin`.
    #[must_use]
    pub fn get_by_symbol(&self, symbol: &str) -> Option<(u64, ExchangeSegment, &str)> {
        self.by_symbol
            .get(symbol)
            .map(|(id, seg, isin)| (*id, *seg, isin.as_str()))
    }

    /// True when this ISIN was EXCLUDED for matching more than one row.
    ///
    /// O(1) average. Distinguishes "the master disagrees with itself about
    /// this security" from "the master has never heard of it" — two failures
    /// that need different operator responses.
    #[must_use]
    pub fn is_ambiguous(&self, isin: &str) -> bool {
        self.ambiguous.contains(isin)
    }

    /// True when `isin` exists in Dhan's master on an NSE equity row in a
    /// non-`EQ` series (e.g. `BE`, `BZ`, `SM`, `ST`). O(1) average.
    #[must_use]
    pub fn is_in_other_series(&self, isin: &str) -> bool {
        self.other_series_isins.contains(isin)
    }

    /// Number of resolvable ISINs.
    #[must_use]
    pub fn len(&self) -> usize {
        self.by_isin.len()
    }

    /// True when nothing resolved — the caller MUST treat this as a failure,
    /// never as "no mismatches found".
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_isin.is_empty()
    }
}

/// Builds the ISIN index (plus O(1) NSE `EQ` symbol fallback and non-`EQ`
/// series exclusion tables) from a parsed master in a single linear pass, per
/// §31.1 item 3 and the 2026-12-29 stock-split rollover fallback.
///
/// Filters primary lookups to NSE cash equity (all three conditions — see
/// [`MasterRow::is_nse_cash_equity`]) and skips empty ISINs: a derivative row
/// carries no ISIN, and an empty-string key would collide every one of them
/// onto a single entry.
///
/// # Complexity
///
/// O(master rows) once — bounded O(1) hash probes per row, including the
/// already-proven-ambiguous checks (see [`IsinIndex`] on why those sets are
/// not `Vec`s). Every subsequent constituent lookup is O(1) average.
#[must_use]
pub fn build_isin_index(master: &[MasterRow]) -> IsinIndex {
    let mut by_isin: HashMap<String, (u64, ExchangeSegment)> = HashMap::new();
    let mut ambiguous: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut by_symbol: HashMap<String, (u64, ExchangeSegment, String)> = HashMap::new();
    let mut ambiguous_symbols: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut other_series_isins: std::collections::HashSet<String> =
        std::collections::HashSet::new();

    for row in master {
        if row.exch_id != "NSE" || row.segment != "E" {
            continue;
        }
        if !row.is_nse_cash_equity() {
            if !row.isin.is_empty() {
                other_series_isins.insert(row.isin.clone());
            }
            continue;
        }

        if !row.isin.is_empty() {
            match by_isin.get(&row.isin) {
                Some(&(existing_id, _)) if existing_id == row.security_id => {
                    // The identical row twice is a duplicate, not a conflict. The
                    // master has carried exact-duplicate lines before; treating
                    // that as ambiguity would reject healthy days.
                }
                Some(_) => {
                    by_isin.remove(&row.isin);
                    ambiguous.insert(row.isin.clone());
                }
                None => {
                    if !ambiguous.contains(&row.isin) {
                        by_isin.insert(
                            row.isin.clone(),
                            (row.security_id, ExchangeSegment::NseEquity),
                        );
                    }
                }
            }
        }

        let ticker = row.nse_equity_ticker().trim().to_uppercase();
        if ticker.is_empty() || ambiguous_symbols.contains(&ticker) {
            continue;
        }
        if row.security_id == 0 || row.isin.is_empty() {
            // A malformed EQ row sharing a live ticker poisons symbol fallback
            // unconditionally regardless of row order in the CSV.
            by_symbol.remove(&ticker);
            ambiguous_symbols.insert(ticker);
            continue;
        }
        match by_symbol.get(&ticker) {
            Some((existing_id, _, existing_isin))
                if *existing_id == row.security_id && *existing_isin == row.isin =>
            {
                // Exact duplicate EQ line: keep.
            }
            Some(_) => {
                by_symbol.remove(&ticker);
                ambiguous_symbols.insert(ticker);
            }
            None => {
                by_symbol.insert(
                    ticker,
                    (
                        row.security_id,
                        ExchangeSegment::NseEquity,
                        row.isin.clone(),
                    ),
                );
            }
        }
    }
    IsinIndex {
        by_isin,
        ambiguous,
        by_symbol,
        ambiguous_symbols,
        other_series_isins,
    }
}

/// Why a single constituent failed to resolve. Every one is NAMED, never a
/// bare count — §31.1 item 4 requires the operator can see which security.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnresolvedReason {
    /// The constituent row carried no ISIN at all.
    NoIsin,
    /// The ISIN matched no NSE cash-equity row in the master.
    IsinNotInMaster,
    /// The ISIN matched more than one row; excluded rather than guessed.
    AmbiguousIsin,
    /// The ISIN resolved, but the master row's symbol disagrees with the
    /// index list's symbol, so one of the two files is stale about this
    /// security. [`join_constituents`] never makes one: refusing the hit would
    /// drop a live stock on its rename day. The app names the mismatch and
    /// keeps the match (`coverage_names`, reason `symbol_differs`).
    SymbolMismatch { master: String, listed: String },
}

/// A constituent that did not resolve, with its name and reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unresolved {
    pub index_name: String,
    pub symbol: String,
    pub isin: String,
    pub reason: UnresolvedReason,
}

/// A resolved constituent → instrument mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedConstituent {
    pub index_name: String,
    pub symbol: String,
    pub isin: String,
    pub security_id: u64,
    pub exchange_segment: ExchangeSegment,
    /// `true` when matched by primary ISIN; `false` when matched via the
    /// NSE `EQ` symbol fallback after `IsinNotInMaster` (e.g. stock-split day).
    pub via_isin: bool,
}

/// Audit record of a constituent whose listed ISIN was absent from Dhan's
/// master (e.g. stock-split ISIN rollover: KMEW 6 Nov, BOSCHLTD 23 Dec,
/// STYLAMIND 8 Jan) and that resolved unambiguously by symbol in NSE series
/// `EQ`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolFallback {
    pub index_name: String,
    pub symbol: String,
    /// Old ISIN carried by the NSE index CSV.
    pub listed_isin: String,
    /// Live new ISIN carried by Dhan's NSE `EQ` master row.
    pub master_isin: String,
    pub security_id: u64,
    pub exchange_segment: ExchangeSegment,
}

/// The outcome of a full join.
#[derive(Debug, Default)]
pub struct JoinOutcome {
    /// Resolved mappings, deduped on the I-P1-11 composite key per index.
    pub resolved: Vec<ResolvedConstituent>,
    /// Every failure, named. Never summarised away.
    pub unresolved: Vec<Unresolved>,
    /// Constituents resolved via the NSE `EQ` symbol fallback after
    /// `IsinNotInMaster` (logged and recorded for auditability).
    pub symbol_fallbacks: Vec<SymbolFallback>,
}

impl JoinOutcome {
    /// Fraction of constituents that failed to resolve, in `[0.0, 1.0]`.
    ///
    /// Returns `1.0` for an empty input — a join over zero constituents has
    /// resolved nothing, and reporting `0.0` (a perfect score) for it is
    /// exactly the false-OK class the charter forbids: "no failures" and
    /// "nothing was attempted" must never render the same.
    #[must_use]
    pub fn unresolved_fraction(&self) -> f64 {
        let total = self.resolved.len() + self.unresolved.len();
        if total == 0 {
            return 1.0;
        }
        ratio(self.unresolved.len(), total)
    }
}

/// NSE membership tolerance, §31.1 item 4 (operator lock 2026-06-08).
///
/// DELIBERATELY separate from — and looser than — the order-critical F&O
/// dangling guard. Raised 0.5% → 2% after the 2026-06-08 live boot degraded
/// the entire universe because 5 stragglers out of 748 (0.67%) exceeded the
/// old bar. Merging the two numbers breaks one of them.
pub const NSE_MEMBERSHIP_TOLERANCE: f64 = 0.02;

/// Joins index constituents to master instruments. §31.1 items 1–6.
///
/// Primary key is ISIN. When a constituent carries a valid ISO-6166 ISIN that
/// is absent from Dhan's master (neither in `EQ` nor in another NSE equity
/// series like `BE`/`BZ`/`SM`/`ST` and not ambiguous — the stock-split ex-date
/// shape where Dhan already carries the new ISIN while NSE index CSVs carry
/// the old ISIN), falls back to matching the share unambiguously by normalized
/// symbol in NSE series `EQ`, stamps `via_isin = false`, carries the master's
/// live ISIN on `ResolvedConstituent`, and appends a [`SymbolFallback`] audit
/// record so the caller logs and persists the fallback.
///
/// Dedup is on the I-P1-11 composite `(security_id, exchange_segment)` WITHIN
/// an index — the same security legitimately appears in many indices, and
/// collapsing across indices would destroy the membership data this exists to
/// produce. If a primary ISIN row arrives later in the same index for a key
/// previously resolved via fallback, the resolved row upgrades to `via_isin =
/// true` and its fallback audit record is removed so primary ISIN always wins.
///
/// # Complexity
///
/// O(constituents) — bounded O(1) hash probes per constituent.
#[must_use]
pub fn join_constituents(constituents: &[Constituent], index: &IsinIndex) -> JoinOutcome {
    let mut out = JoinOutcome::default();
    let mut seen: HashMap<(String, u64, ExchangeSegment), (usize, Option<usize>)> =
        HashMap::with_capacity(constituents.len());
    let mut fallback_slots: Vec<Option<SymbolFallback>> = Vec::new();

    for c in constituents {
        let isin = c.isin.trim().to_uppercase();
        let symbol = c.symbol.trim().to_uppercase();

        if isin.is_empty() {
            out.unresolved.push(Unresolved {
                index_name: c.index_name.clone(),
                symbol,
                isin,
                reason: UnresolvedReason::NoIsin,
            });
            continue;
        }
        let (security_id, segment, resolved_isin, via_isin, fallback_listed_isin) =
            if let Some((security_id, segment)) = index.get(&isin) {
                (security_id, segment, isin, true, None)
            } else if index.is_ambiguous(&isin) {
                out.unresolved.push(Unresolved {
                    index_name: c.index_name.clone(),
                    symbol,
                    isin,
                    reason: UnresolvedReason::AmbiguousIsin,
                });
                continue;
            } else if !symbol.is_empty()
                && isin_check_digit_ok(&isin)
                && !index.is_in_other_series(&isin)
                && let Some((security_id, segment, master_isin)) = index.get_by_symbol(&symbol)
                && !index.is_ambiguous(master_isin)
            {
                (
                    security_id,
                    segment,
                    master_isin.to_owned(),
                    false,
                    Some(isin),
                )
            } else {
                out.unresolved.push(Unresolved {
                    index_name: c.index_name.clone(),
                    symbol,
                    isin,
                    reason: UnresolvedReason::IsinNotInMaster,
                });
                continue;
            };

        // I-P1-11 dedup, scoped to the index. Primary ISIN always wins in O(1)
        // over an earlier fallback row for the same `(index_name, security_id, segment)`.
        let key = (c.index_name.clone(), security_id, segment);
        if let Some(&mut (existing_idx, ref mut fallback_slot)) = seen.get_mut(&key) {
            if via_isin && let Some(slot) = fallback_slot.take() {
                out.resolved[existing_idx].via_isin = true;
                out.resolved[existing_idx].isin = resolved_isin;
                fallback_slots[slot] = None;
            }
            continue;
        }
        let fallback_slot = fallback_listed_isin.map(|listed_isin| {
            let slot = fallback_slots.len();
            fallback_slots.push(Some(SymbolFallback {
                index_name: c.index_name.clone(),
                symbol: symbol.clone(),
                listed_isin,
                master_isin: resolved_isin.clone(),
                security_id,
                exchange_segment: segment,
            }));
            slot
        });
        let idx = out.resolved.len();
        seen.insert(key, (idx, fallback_slot));
        out.resolved.push(ResolvedConstituent {
            index_name: c.index_name.clone(),
            symbol,
            isin: resolved_isin,
            security_id,
            exchange_segment: segment,
            via_isin,
        });
    }
    out.symbol_fallbacks = fallback_slots.into_iter().flatten().collect();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a master CSV body big enough to clear the plausibility floor.
    /// Real rows first, then filler — so tests exercise the real rows while
    /// the floor (a truncation tripwire, not the subject of these tests) is
    /// satisfied honestly rather than by lowering it.
    fn master_with(header: &str, real: &[&str]) -> String {
        let mut s = String::from(header);
        for r in real {
            s.push('\n');
            s.push_str(r);
        }
        for i in 0..MIN_PLAUSIBLE_MASTER_ROWS {
            s.push_str(&format!(
                "\n{},INE{:09}X,FILLER{i},NSE,E,EQ",
                900_000 + i,
                i
            ));
        }
        s
    }

    const HEADER: &str = "SECURITY_ID,ISIN,SYMBOL_NAME,EXCH_ID,SEGMENT,SERIES";

    #[test]
    fn parse_detailed_master_keeps_only_unambiguous_reported_nse_cash_equity_mtf_terms() {
        let header = format!("{HEADER},Instrument,Mtf_Leverage");
        let body = master_with(
            &header,
            &[
                "1,INE1,ONE,NSE,E,EQ,EQUITY,1.00",
                "2,INE2,TWO,NSE,E,EQ,EQUITY,0.00",
                "3,INE3,THREE,NSE,E,EQ,EQUITY, 3.57 ",
                "3,INE3,THREE,BSE,E,EQ,EQUITY,4.00",
                "4,INE4,FOUR,NSE,E,BE,EQUITY,3.00",
                "5,INE5,FIVE,NSE,D,EQ,FUTSTK,3.00",
                "6,INE6,SIX,NSE,E,EQ,EQUITY,NaN",
                "7,INE7,SEVEN,NSE,E,EQ,EQUITY,",
                "8,INE8,EIGHT,NSE,E,EQ,EQUITY,-2",
                "9,INE9,NINE,NSE,E,EQ,EQUITY,4.0",
                "9,INEX,OTHER,NSE,E,EQ,EQUITY,0",
                "10,INE10,TEN,NSE,E,EQ,EQUITY",
                "11,INE11,ELEVEN,NSE,E,EQ,EQUITY,0.4",
                "12,,MISSING ISIN,NSE,E,EQ,EQUITY,3",
                "13,INE13,THIRTEEN,NSE,E,EQ,INDEX,3",
                "14,INE14,FOURTEEN,NSE,E,EQ,EQUITY,1e2",
                "0,INE0,ZERO SID,NSE,E,EQ,EQUITY,2",
            ],
        );
        let parsed = parse_detailed_master(&body).unwrap();
        assert_eq!(
            parsed.mtf_leverage_by_security_id,
            HashMap::from([(1, 1.0), (2, 0.0), (3, 3.57)])
        );
        assert_eq!(parse_master_csv(&body).unwrap(), parsed.rows);
        let legacy = master_with(HEADER, &["1,INE1,ONE,NSE,E,EQ"]);
        let ambiguous = master_with(
            &format!("{header},MTF_LEVERAGE"),
            &["1,INE1,ONE,NSE,E,EQ,EQUITY,1,3"],
        );
        assert!(
            parse_detailed_master(&ambiguous)
                .unwrap()
                .mtf_leverage_by_security_id
                .is_empty()
        );
        assert!(
            parse_detailed_master(&legacy)
                .unwrap()
                .mtf_leverage_by_security_id
                .is_empty()
        );
    }

    #[test]
    fn test_parse_master_csv_reads_columns_by_name_not_position() {
        // The vendor has already reordered and added columns once (the
        // 2026-07-14 live crawl). A positional parser would read the wrong
        // column and produce plausible-looking garbage.
        let csv = master_with(
            "SERIES,EXCH_ID,SECURITY_ID,EXTRA_CO_COLUMN,SYMBOL_NAME,SEGMENT,ISIN",
            &["EQ,NSE,2885,ignored,RELIANCE,E,INE002A01018"],
        )
        // filler rows follow the ORIGINAL column order, so rebuild them here
        .lines()
        .take(2)
        .collect::<Vec<_>>()
        .join("\n");
        // Only two lines: header + the real row. Bypass the floor by asserting
        // the specific error, which proves parsing reached the floor check.
        let err = parse_master_csv(&csv).unwrap_err();
        assert!(
            matches!(err, MasterParseError::ImplausiblyFewRows { rows: 1, .. }),
            "the reordered header must PARSE (reaching the row floor); got {err:?}"
        );
    }

    #[test]
    fn test_parse_master_csv_strips_bom_so_the_first_column_still_resolves() {
        // Unstripped, a BOM corrupts only the FIRST header name — so
        // SECURITY_ID goes missing while every other column resolves fine.
        // The failure is a MissingColumn on a column that is plainly present.
        let csv = format!("\u{feff}{}", master_with(HEADER, &[]));
        let rows = parse_master_csv(&csv).expect("a BOM must not break the header");
        assert_eq!(rows.len(), MIN_PLAUSIBLE_MASTER_ROWS);
    }

    #[test]
    fn test_parse_master_csv_normalises_crlf_so_the_last_column_matches() {
        // With CRLF unhandled, SERIES reads "EQ\r" and never equals "EQ" —
        // so EVERY equity row silently fails is_nse_cash_equity and the ISIN
        // index comes out empty. No error, no rows, total failure.
        let body = master_with(HEADER, &["2885,INE002A01018,RELIANCE,NSE,E,EQ"]);
        let crlf = body.replace('\n', "\r\n");
        let rows = parse_master_csv(&crlf).expect("CRLF must parse");
        let reliance = rows
            .iter()
            .find(|r| r.security_id == 2885)
            .expect("the real row survived");
        assert_eq!(reliance.series, "EQ", "trailing CR must be stripped");
        assert!(
            reliance.is_nse_cash_equity(),
            "a CRLF file must still yield cash-equity rows"
        );
    }

    #[test]
    fn test_parse_master_csv_honours_quoted_fields_containing_commas() {
        let body = master_with(HEADER, &["2885,INE002A01018,\"RELIANCE, LTD\",NSE,E,EQ"]);
        let rows = parse_master_csv(&body).expect("quoted field must parse");
        let r = rows.iter().find(|r| r.security_id == 2885).unwrap();
        assert_eq!(
            r.symbol_name, "RELIANCE, LTD",
            "a quoted comma must not split the field and shift every column after it"
        );
    }

    #[test]
    fn test_parse_master_csv_rejects_a_missing_required_column() {
        let body = master_with("SECURITY_ID,SYMBOL_NAME,EXCH_ID,SEGMENT,SERIES", &[]);
        assert_eq!(
            parse_master_csv(&body).unwrap_err(),
            MasterParseError::MissingColumn("ISIN"),
            "the ISIN column is the join key — its absence must reject, not degrade"
        );
    }

    #[test]
    fn test_parse_master_csv_rejects_an_html_error_page() {
        // The realistic hostile body: a WAF block page. It contains commas, so
        // it "parses" — and must still be refused.
        let html = "<html><head><title>403, Forbidden</title></head><body>Denied</body></html>";
        let err = parse_master_csv(html).unwrap_err();
        assert!(
            matches!(err, MasterParseError::MissingColumn(_)),
            "an HTML body must be refused, got {err:?}"
        );
    }

    #[test]
    fn test_parse_master_csv_rejects_an_empty_body() {
        assert_eq!(parse_master_csv("").unwrap_err(), MasterParseError::Empty);
        assert_eq!(
            parse_master_csv("   \n  \n").unwrap_err(),
            MasterParseError::Empty,
            "whitespace-only must be Empty, not a header of blanks"
        );
    }

    #[test]
    fn test_parse_master_csv_rejects_a_truncated_transfer() {
        // A transfer cut short parses cleanly into a handful of rows. Without
        // the floor this is indistinguishable from a real (tiny) master, and
        // the day's mapping would be built from a fragment.
        let body = master_with(HEADER, &["2885,INE002A01018,RELIANCE,NSE,E,EQ"])
            .lines()
            .take(4)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(matches!(
            parse_master_csv(&body).unwrap_err(),
            MasterParseError::ImplausiblyFewRows { .. }
        ));
    }

    #[test]
    fn test_parse_master_csv_drops_a_few_bad_rows_but_rejects_systematic_failure() {
        // A handful of corrupt rows is normal in a vendor file and must not
        // take the day down...
        let mut body = master_with(HEADER, &["2885,INE002A01018,RELIANCE,NSE,E,EQ"]);
        body.push_str("\nNOT_A_NUMBER,INE999,BROKEN,NSE,E,EQ");
        let rows = parse_master_csv(&body).expect("one bad row in ~1000 must not reject");
        assert!(rows.iter().all(|r| r.symbol_name != "BROKEN"));

        // ...but a wrong-delimiter file fails EVERY row and must be refused.
        let semicolons = master_with(HEADER, &[]).replace(',', ";");
        let err = parse_master_csv(&semicolons).unwrap_err();
        assert!(
            matches!(
                err,
                MasterParseError::MissingColumn(_) | MasterParseError::TooManyBadRows { .. }
            ),
            "a wrong-delimiter file must be refused, got {err:?}"
        );
    }

    /// Skipped rows under the tolerance used to leave no count anywhere.
    #[test]
    fn test_regression_parse_detailed_master_reports_the_rows_it_skipped() {
        let clean = parse_detailed_master(&master_with(HEADER, &[])).expect("clean file");
        assert_eq!((clean.bad_rows, clean.total_rows), (0, clean.rows.len()));
        assert!(clean.bad_row_samples.is_empty());

        let mut body = master_with(HEADER, &[]);
        body.push_str("\nNOT_A_NUMBER,INE999,BROKEN,NSE,E,EQ");
        let parsed = parse_detailed_master(&body).expect("one bad row is tolerated");
        assert_eq!(parsed.bad_rows, 1);
        assert_eq!(parsed.total_rows, clean.total_rows + 1);
        assert_eq!(parsed.rows.len(), clean.rows.len());
        assert_eq!(parsed.bad_row_samples, [parsed.total_rows]);
    }

    #[test]
    fn test_parse_master_csv_never_invents_security_id_zero() {
        // A row whose id will not parse must be a BAD ROW, never id 0.
        // Instrument 0 is a real subscribable id space, so defaulting there
        // would silently subscribe the wrong thing.
        let mut body = master_with(HEADER, &[]);
        body.push_str("\n,INE111111111,NOID,NSE,E,EQ");
        let rows = parse_master_csv(&body).expect("one bad row tolerated");
        assert!(
            !rows.iter().any(|r| r.security_id == 0),
            "an unparseable SECURITY_ID must drop the row, never become id 0"
        );
    }

    #[test]
    fn test_is_nse_cash_equity_requires_all_three_conditions() {
        let base = MasterRow {
            security_id: 1,
            isin: "INE002A01018".into(),
            symbol_name: "RELIANCE".into(),
            exch_id: "NSE".into(),
            segment: "E".into(),
            series: "EQ".into(),
            class: InstrumentClass::Equity,
            expiry_ymd: 0,
            strike_paise: 0,
            option_leg: OptionLeg::None,
            underlying_symbol: String::new(),
            lot_size: 0,
        };
        assert!(base.is_nse_cash_equity());
        // BSE also lists series EQ — a constituent resolved there is a
        // wrong-exchange subscription that looks healthy.
        assert!(
            !MasterRow {
                exch_id: "BSE".into(),
                ..base.clone()
            }
            .is_nse_cash_equity()
        );
        // Derivative segment.
        assert!(
            !MasterRow {
                segment: "D".into(),
                ..base.clone()
            }
            .is_nse_cash_equity()
        );
        // Trade-to-trade series is NOT the cash series.
        assert!(
            !MasterRow {
                series: "BE".into(),
                ..base
            }
            .is_nse_cash_equity()
        );
    }

    // ---- derivative columns (added 2026-08-19 for the contract universe) ----

    /// The six-column header every fixture and caller used before the
    /// derivative columns existed. If this ever fails, a widening became a
    /// breaking change.
    #[test]
    fn test_a_six_column_master_still_parses_and_reads_as_no_derivatives() {
        let body = master_with(HEADER, &["2885,INE002A01018,RELIANCE,NSE,E,EQ"]);
        let rows = parse_master_csv(&body).expect("the six join columns are still sufficient");
        let r = rows
            .iter()
            .find(|r| r.security_id == 2885)
            .expect("present");
        assert_eq!(
            r.class,
            InstrumentClass::Other,
            "absent column reads as Other"
        );
        assert_eq!(r.expiry_ymd, 0);
        assert_eq!(r.strike_paise, 0);
        assert_eq!(r.option_leg, OptionLeg::None);
        assert!(r.underlying_symbol.is_empty());
        assert!(r.is_nse_cash_equity(), "the equity join is unaffected");
    }

    #[test]
    fn test_a_detailed_master_row_carries_its_derivative_fields() {
        let header = format!(
            "{HEADER},INSTRUMENT,SM_EXPIRY_DATE,STRIKE_PRICE,OPTION_TYPE,UNDERLYING_SYMBOL"
        );
        let body = master_with(
            &header,
            &["44311,,NIFTY28AUG2524500CE,NSE,D,,OPTIDX,2026-08-28,24500.000000,CE,NIFTY"],
        );
        let r = rows_by_id(&body, 44311);
        assert_eq!(r.class, InstrumentClass::IndexOption);
        assert_eq!(r.expiry_ymd, 20260828);
        assert_eq!(r.strike_paise, 2_450_000, "24500 rupees is 2,450,000 paise");
        assert_eq!(r.option_leg, OptionLeg::Call);
        assert_eq!(r.underlying_symbol, "NIFTY");
        // The header above carries no `LOT_SIZE`, so this row reports the
        // absent sentinel rather than a guess.
        assert_eq!(r.lot_size, 0);
    }

    #[test]
    fn test_lot_size_is_read_from_the_detailed_master_column() {
        // `LOT_SIZE` is the DETAILED master's own column name
        // (`docs/dhan-ref/09-instrument-master.md`), and the detailed CSV is
        // what this lane downloads — so this is the real header, not a
        // convenient one.
        let header = format!(
            "{HEADER},INSTRUMENT,SM_EXPIRY_DATE,STRIKE_PRICE,OPTION_TYPE,UNDERLYING_SYMBOL,LOT_SIZE"
        );
        let body = master_with(
            &header,
            &[
                "44311,,NIFTY28AUG2524500CE,NSE,D,,OPTIDX,2026-08-28,24500.000000,CE,NIFTY,75",
                "55001,,RELIANCE28AUG253000CE,NSE,D,,OPTSTK,2026-08-28,3000.000000,CE,RELIANCE,250",
            ],
        );
        // Per contract, not one figure for the file: two real contracts on the
        // same day carry genuinely different multipliers, and a single shared
        // default would rank one of them in the wrong unit.
        assert_eq!(rows_by_id(&body, 44311).lot_size, 75);
        assert_eq!(rows_by_id(&body, 55001).lot_size, 250);
    }

    #[test]
    fn test_every_unusable_lot_size_collapses_to_the_absent_sentinel() {
        let header = format!("{HEADER},INSTRUMENT,LOT_SIZE");
        let body = master_with(
            &header,
            &[
                "1,,BLANK,NSE,D,,OPTSTK,",
                "2,,TEXT,NSE,D,,OPTSTK,NA",
                "3,,NEGATIVE,NSE,D,,OPTSTK,-75",
                "4,,ZERO,NSE,D,,OPTSTK,0",
                "5,,ZERODECIMAL,NSE,D,,OPTSTK,0.0",
                "6,,FRACTIONAL,NSE,D,,OPTSTK,75.5",
                "7,,NAN,NSE,D,,OPTSTK,NaN",
                "8,,INFINITE,NSE,D,,OPTSTK,inf",
                "9,,PADDED,NSE,D,,OPTSTK,  75  ",
            ],
        );
        // Blank, non-numeric, negative, zero, an exact-zero decimal, a
        // FRACTIONAL value, NaN and infinity are all the SAME answer — we do
        // not know this contract's multiplier — and every one must land on 0
        // so the single downstream refusal covers them all.
        //
        // The fractional case is the one worth stating: `75.5` is not a count
        // of units in a contract, and truncating it to 75 would silently
        // mis-scale that contract's rank against every other contract for the
        // life of the artifact. A wrong lot size is worse than an absent one —
        // absent is refused loudly at the map build, wrong is believed.
        for id in [1_u64, 2, 3, 4, 5, 6, 7, 8] {
            assert_eq!(rows_by_id(&body, id).lot_size, 0, "id {id}");
        }
        // Padding is NOT unusable — the parser trims, as it does elsewhere.
        assert_eq!(rows_by_id(&body, 9).lot_size, 75);
    }

    #[test]
    fn the_vendors_own_decimal_lot_size_shape_is_read_not_refused() {
        // MEASURED against `images.dhan.co/api-data/api-scrip-master-detailed.csv`
        // on 2026-09-09: the live file writes `LOT_SIZE` as `1.0`, never `1`.
        //
        // Until this test existed the parser used `parse::<u32>()`, which is
        // an `Err` on every one of those, so EVERY contract in the master read
        // as having no lot size. The consequence was not cosmetic: the ranking
        // sort key divides by the lot size, and a leg without one is refused
        // at the contract-to-underlying map build — so the map published
        // empty, no tick could be attributed to an underlying, and the
        // top-volume ranking produced zero rows all session while every
        // counter read healthy (box, 2026-09-09: 115,052 artifact rows all
        // carrying lot size 0; 113,746 option legs refused; map size 0).
        //
        // The test that guarded this column was green throughout, because its
        // fixtures were `75` and `250`. A fixture that does not carry the
        // vendor's own shape proves nothing about the vendor, which is why
        // these values are copied from the live file rather than invented.
        let header = format!("{HEADER},INSTRUMENT,LOT_SIZE");
        let body = master_with(
            &header,
            &[
                "1,,CURRENCYFUT,NSE,D,,FUTCUR,1.0",
                "2,,NIFTYOPT,NSE,D,,OPTIDX,75.0",
                "3,,BANKOPT,NSE,D,,OPTIDX,35.0",
                "4,,STOCKOPT,NSE,D,,OPTSTK,250.0",
                "5,,INTEGERFORM,NSE,D,,OPTSTK,600",
            ],
        );
        assert_eq!(rows_by_id(&body, 1).lot_size, 1);
        assert_eq!(rows_by_id(&body, 2).lot_size, 75);
        assert_eq!(rows_by_id(&body, 3).lot_size, 35);
        assert_eq!(rows_by_id(&body, 4).lot_size, 250);
        // The integer form must keep working: the vendor is free to change
        // back, and a parser that only handled decimals would break the same
        // way in the other direction.
        assert_eq!(rows_by_id(&body, 5).lot_size, 600);
    }

    #[test]
    fn parse_lot_size_refuses_what_is_not_a_whole_positive_count() {
        // Direct unit coverage of the helper, so the shape is pinned even if
        // the CSV fixtures above are ever restructured.
        assert_eq!(parse_lot_size("75"), 75);
        assert_eq!(parse_lot_size("75.0"), 75);
        assert_eq!(parse_lot_size("75.000000"), 75);
        assert_eq!(parse_lot_size(" 1.0 "), 1);
        assert_eq!(parse_lot_size("4294967295"), u32::MAX);
        for bad in [
            "",
            "  ",
            "NA",
            "-1",
            "-1.0",
            "0",
            "0.0",
            "75.5",
            "0.9",
            "NaN",
            "inf",
            "-inf",
            "1e400",
            "4294967296",
            "4294967296.0",
        ] {
            assert_eq!(parse_lot_size(bad), 0, "input {bad:?}");
        }
    }

    #[test]
    fn test_a_short_row_reads_lot_size_as_absent_rather_than_failing() {
        // The optional-column rule this parser already applies everywhere: a
        // row that ends before an optional column is missing that field, never
        // a parse error that would drop the whole master and collapse the
        // universe to the four index fallbacks.
        let header = format!("{HEADER},INSTRUMENT,SM_EXPIRY_DATE,LOT_SIZE");
        let body = master_with(&header, &["44311,,NIFTY,NSE,D,,OPTIDX"]);
        let r = rows_by_id(&body, 44311);
        assert_eq!(r.lot_size, 0);
        assert_eq!(
            r.class,
            InstrumentClass::IndexOption,
            "the row still parses"
        );
    }

    #[test]
    fn test_parse_expiry_ymd_accepts_both_vendor_forms_and_refuses_the_rest() {
        assert_eq!(parse_expiry_ymd("2026-08-28"), 20260828);
        assert_eq!(parse_expiry_ymd("2026-08-28 14:30:00"), 20260828);
        assert_eq!(parse_expiry_ymd("2026-08-28T14:30:00"), 20260828);
        assert_eq!(parse_expiry_ymd("  2026-08-28  "), 20260828);
        // Refusals — every one of these must read as "no expiry", never as a
        // date that could win the nearest-expiry slot.
        assert_eq!(parse_expiry_ymd(""), 0);
        assert_eq!(parse_expiry_ymd("0"), 0);
        assert_eq!(parse_expiry_ymd("not-a-date"), 0);
        assert_eq!(parse_expiry_ymd("2026-13-01"), 0, "month 13");
        assert_eq!(parse_expiry_ymd("2026-08-32"), 0, "day 32");
        assert_eq!(parse_expiry_ymd("1969-12-31"), 0, "before the floor");
    }

    #[test]
    fn test_an_impossible_calendar_date_is_refused_per_month() {
        // A flat 1..=31 day bound accepts 2026-02-31, which packs to 20260231
        // — earlier than every real February expiry, so it is exactly the
        // value that wins the nearest-expiry slot and collapses a chain.
        assert_eq!(parse_expiry_ymd("2026-02-31"), 0);
        assert_eq!(parse_expiry_ymd("2026-02-30"), 0);
        assert_eq!(parse_expiry_ymd("2026-04-31"), 0, "April has 30");
        assert_eq!(parse_expiry_ymd("2026-06-31"), 0);
        assert_eq!(parse_expiry_ymd("2026-09-31"), 0);
        assert_eq!(parse_expiry_ymd("2026-11-31"), 0);
        // Real dates still pass, leap years included.
        assert_eq!(parse_expiry_ymd("2026-02-28"), 20260228);
        assert_eq!(parse_expiry_ymd("2028-02-29"), 20280229, "leap year");
        assert_eq!(parse_expiry_ymd("2026-02-29"), 0, "not a leap year");
        assert_eq!(parse_expiry_ymd("2000-02-29"), 20000229, "400-year rule");
        assert_eq!(parse_expiry_ymd("1900-02-29"), 0, "100-year rule");
        assert_eq!(parse_expiry_ymd("2026-12-31"), 20261231);
    }

    #[test]
    fn test_header_case_does_not_decide_whether_a_column_exists() {
        // Values were uppercased and header names were not, and the asymmetry
        // was dangerous in one direction only: a mandatory column in the wrong
        // case fails LOUD, an optional one fails SILENT — every row would
        // classify as Other and the whole derivative set would come back empty
        // looking exactly like a market with no derivatives.
        let header = "security_id,isin,Symbol_Name,exch_id,segment,series,\
                      Instrument,sm_expiry_date,Strike_Price,option_type,underlying_symbol";
        let body = master_with(
            header,
            &["44311,,NIFTY,NSE,D,,OPTIDX,2026-08-28,24500.000000,CE,NIFTY"],
        );
        let r = rows_by_id(&body, 44311);
        assert_eq!(r.class, InstrumentClass::IndexOption);
        assert_eq!(r.expiry_ymd, 20260828);
        assert_eq!(r.strike_paise, 2_450_000);
        assert_eq!(r.option_leg, OptionLeg::Call);
    }

    #[test]
    fn test_expiry_packing_orders_the_same_way_calendar_time_does() {
        // The whole nearest-expiry selection is an integer comparison on this
        // packing. If the packing ever stops being monotonic in calendar
        // order, the selector silently picks the wrong month.
        let mut days = [
            parse_expiry_ymd("2027-01-01"),
            parse_expiry_ymd("2026-09-01"),
            parse_expiry_ymd("2026-08-28"),
            parse_expiry_ymd("2026-12-31"),
        ];
        days.sort_unstable();
        assert_eq!(days, [20260828, 20260901, 20261231, 20270101]);
    }

    #[test]
    fn test_parse_strike_paise_rounds_and_refuses_nonsense() {
        assert_eq!(parse_strike_paise("24500.000000"), 2_450_000);
        assert_eq!(parse_strike_paise("24500"), 2_450_000);
        assert_eq!(parse_strike_paise("1234.55"), 123_455);
        // Vendor float drift must round to the intended strike, not floor to
        // one paise below it.
        assert_eq!(parse_strike_paise("24500.999999"), 2_450_100);
        assert_eq!(parse_strike_paise("0.000000"), 0, "a future has no strike");
        assert_eq!(parse_strike_paise("-100"), 0);
        assert_eq!(parse_strike_paise("NaN"), 0);
        assert_eq!(parse_strike_paise("inf"), 0);
        assert_eq!(parse_strike_paise(""), 0);
    }

    #[test]
    fn test_from_master_field_classifies_unknown_codes_rather_than_panicking() {
        // annexure-enums.md: no panic on an unknown code, ever.
        assert_eq!(
            InstrumentClass::from_master_field("SOMETHING_NEW"),
            InstrumentClass::Other
        );
        assert_eq!(
            InstrumentClass::from_master_field(""),
            InstrumentClass::Other
        );
        assert_eq!(OptionLeg::from_master_field("XX"), OptionLeg::None);
        assert_eq!(OptionLeg::from_master_field(""), OptionLeg::None);
        // Currency derivatives remain out of scope -> Other.
        assert_eq!(
            InstrumentClass::from_master_field("OPTCUR"),
            InstrumentClass::Other
        );
        assert_eq!(
            InstrumentClass::from_master_field("FUTCUR"),
            InstrumentClass::Other
        );
        // MCX commodity derivatives (Wave 47).
        assert_eq!(
            InstrumentClass::from_master_field("FUTCOM"),
            InstrumentClass::CommodityFuture
        );
        assert_eq!(
            InstrumentClass::from_master_field("OPTFUT"),
            InstrumentClass::CommodityOption
        );
    }

    #[test]
    fn test_is_option_and_is_future_split_the_classes() {
        assert!(InstrumentClass::IndexOption.is_option());
        assert!(InstrumentClass::StockOption.is_option());
        assert!(InstrumentClass::CommodityOption.is_option());
        assert!(!InstrumentClass::IndexFuture.is_option());
        assert!(!InstrumentClass::CommodityFuture.is_option());
        assert!(InstrumentClass::IndexFuture.is_future());
        assert!(InstrumentClass::StockFuture.is_future());
        assert!(InstrumentClass::CommodityFuture.is_future());
        assert!(!InstrumentClass::CommodityOption.is_future());
        assert!(!InstrumentClass::Equity.is_future());
        assert!(!InstrumentClass::Equity.is_option());
    }

    #[test]
    fn test_is_commodity() {
        assert!(InstrumentClass::CommodityFuture.is_commodity());
        assert!(InstrumentClass::CommodityOption.is_commodity());
        for non_comm in [
            InstrumentClass::Index,
            InstrumentClass::Equity,
            InstrumentClass::IndexFuture,
            InstrumentClass::StockFuture,
            InstrumentClass::IndexOption,
            InstrumentClass::StockOption,
            InstrumentClass::Other,
        ] {
            assert!(
                !non_comm.is_commodity(),
                "{non_comm:?} must not classify as commodity"
            );
        }
    }

    #[test]
    fn test_a_row_too_short_for_an_optional_column_is_kept_not_rejected() {
        // A truncated trailing field on an equity row must not reject the row
        // — the six mandatory columns are all it needs to be a valid equity.
        let header = format!(
            "{HEADER},INSTRUMENT,SM_EXPIRY_DATE,STRIKE_PRICE,OPTION_TYPE,UNDERLYING_SYMBOL"
        );
        let body = master_with(&header, &["2885,INE002A01018,RELIANCE,NSE,E,EQ"]);
        let r = rows_by_id(&body, 2885);
        assert!(r.is_nse_cash_equity(), "the short row survives");
        assert_eq!(
            r.class,
            InstrumentClass::Other,
            "missing field reads absent"
        );
    }

    /// Parses `body` and returns the row with `id`, panicking with a useful
    /// message when absent. Keeps the derivative tests to one line each.
    fn rows_by_id(body: &str, id: u64) -> MasterRow {
        parse_master_csv(body)
            .expect("fixture parses")
            .into_iter()
            .find(|r| r.security_id == id)
            .unwrap_or_else(|| panic!("row {id} missing from the parsed master"))
    }

    fn row(id: u64, isin: &str, sym: &str) -> MasterRow {
        MasterRow {
            security_id: id,
            isin: isin.into(),
            symbol_name: sym.into(),
            exch_id: "NSE".into(),
            segment: "E".into(),
            series: "EQ".into(),
            class: InstrumentClass::Equity,
            expiry_ymd: 0,
            strike_paise: 0,
            option_leg: OptionLeg::None,
            underlying_symbol: String::new(),
            lot_size: 0,
        }
    }

    #[test]
    fn test_build_isin_index_excludes_an_ambiguous_isin_rather_than_guessing() {
        // Two rows, one ISIN, DIFFERENT ids: the master disagrees with itself.
        // Picking either is a coin flip that subscribes a possibly-wrong
        // instrument and reports success.
        let master = vec![
            row(1, "INE002A01018", "RELIANCE"),
            row(2, "INE002A01018", "RELIANCE"),
        ];
        let index = build_isin_index(&master);
        assert!(
            index.get("INE002A01018").is_none(),
            "an ambiguous ISIN must not resolve"
        );
        assert_eq!(index.ambiguous.len(), 1);
        assert!(index.ambiguous.contains("INE002A01018"));
    }

    #[test]
    fn test_isin_index_is_ambiguous_separates_excluded_from_never_seen() {
        // The whole point of keeping the excluded set: "the master disagrees
        // with itself about this security" and "the master has never heard of
        // it" are different failures and need different operator responses.
        let index = build_isin_index(&[
            row(1, "INE002A01018", "RELIANCE"),
            row(2, "INE002A01018", "RELIANCE"),
            row(3, "INE009A01021", "INFY"),
        ]);
        assert!(index.is_ambiguous("INE002A01018"), "excluded for colliding");
        assert!(!index.is_ambiguous("INE009A01021"), "resolved cleanly");
        assert!(!index.is_ambiguous("INE999Z01099"), "never seen at all");
    }

    #[test]
    fn test_build_isin_index_stays_linear_when_most_isins_are_ambiguous() {
        // REGRESSION (2026-08-11): `ambiguous` was a Vec and the "already
        // proven ambiguous" check was `.iter().any(...)` INSIDE the per-row
        // loop, so a master where many ISINs collide degenerated to Θ(n²) —
        // minutes of CPU on the boot path with no timeout above it. This
        // shape (every ISIN colliding, then a third row per ISIN hitting the
        // exact scan) is the worst case; a Vec-backed build spends ~A probes
        // per row here, a set-backed one spends 1.
        //
        // The fixture size is MEASURED, not guessed. Release-build timings of
        // both forms on this exact shape: 3,000 ISINs → Vec 25 ms / set
        // 0.7 ms; 10,000 → 254 ms / 2.5 ms; 25,000 → 1.58 s / 6.1 ms; 45,000
        // → 5.24 s / 13.3 ms. A 3,000-ISIN fixture would therefore NOT bite a
        // regression at any sane threshold — 20,000 is the smallest round
        // size whose quadratic form is comfortably seconds while the linear
        // form stays milliseconds, with debug builds slowing both alike.
        let mut master = Vec::new();
        for i in 0..20_000u64 {
            let isin = format!("INE{i:09}");
            master.push(row(i * 2 + 1, &isin, "SYM"));
            master.push(row(i * 2 + 2, &isin, "SYM"));
            // The third row is what re-probed the ambiguous list every time.
            master.push(row(i * 2 + 3, &isin, "SYM"));
        }
        let started = std::time::Instant::now();
        let index = build_isin_index(&master);
        let elapsed = started.elapsed();

        assert_eq!(index.len(), 0, "every ISIN collided, so none resolve");
        assert_eq!(index.ambiguous.len(), 20_000);
        // Generous by design: this must fail on Θ(n²), never on a slow CI box.
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "build_isin_index took {elapsed:?} for 60,000 rows — the \
             ambiguity check has regressed to a linear scan"
        );
    }

    #[test]
    fn test_build_isin_index_treats_an_exact_duplicate_row_as_one_not_a_conflict() {
        // The master has carried exact-duplicate lines. Treating that as
        // ambiguity would reject healthy days.
        let master = vec![
            row(1, "INE002A01018", "RELIANCE"),
            row(1, "INE002A01018", "RELIANCE"),
        ];
        let index = build_isin_index(&master);
        assert_eq!(
            index.get("INE002A01018"),
            Some((1, ExchangeSegment::NseEquity))
        );
        assert!(index.ambiguous.is_empty());
    }

    #[test]
    fn test_build_isin_index_ambiguity_is_sticky_across_a_later_third_row() {
        // Once excluded, a third row for the same ISIN must not silently
        // re-admit it into the index.
        let master = vec![
            row(1, "INE002A01018", "RELIANCE"),
            row(2, "INE002A01018", "RELIANCE"),
            row(3, "INE002A01018", "RELIANCE"),
        ];
        let index = build_isin_index(&master);
        assert!(
            index.get("INE002A01018").is_none(),
            "a third row must not resurrect an ISIN already proven ambiguous"
        );
    }

    #[test]
    fn test_build_isin_index_skips_empty_isins_so_derivatives_do_not_collide() {
        // Derivative rows carry no ISIN. An empty-string key would collapse
        // every one of them onto a single entry, and a constituent with a
        // blank ISIN would then "resolve" to whichever derivative won.
        let mut d1 = row(100, "", "NIFTY24000CE");
        d1.segment = "D".into();
        let mut d2 = row(101, "", "NIFTY24100CE");
        d2.segment = "D".into();
        let index = build_isin_index(&[d1, d2, row(1, "INE002A01018", "RELIANCE")]);
        assert_eq!(
            index.len(),
            1,
            "only the ISIN-bearing equity row is indexed"
        );
        assert!(index.get("").is_none());
    }

    #[test]
    fn test_split_csv_line_keeps_the_last_column_when_an_earlier_field_is_quoted() {
        // This is the exact shape that loses an NSE constituent: the company
        // name carries a quoted comma and the ISIN is LAST, so a naive
        // `split(',')` yields 6 fields and the join key lands in the wrong
        // slot — a silently dropped stock, not an error.
        let mut out = Vec::new();
        split_csv_line(
            "\"Foo, Bar Ltd.\",Energy,RELIANCE,EQ,INE002A01018",
            &mut out,
        );
        assert_eq!(out.len(), 5, "a quoted comma must not create a field");
        assert_eq!(out[0], "Foo, Bar Ltd.");
        assert_eq!(out[2], "RELIANCE");
        assert_eq!(out[4], "INE002A01018", "the ISIN must stay last");

        // Reuse clears: a longer line must not leave stale trailing fields.
        split_csv_line("a,b", &mut out);
        assert_eq!(out, vec!["a".to_string(), "b".to_string()]);
    }

    fn con(index: &str, sym: &str, isin: &str) -> Constituent {
        Constituent {
            index_name: index.into(),
            symbol: sym.into(),
            isin: isin.into(),
        }
    }

    #[test]
    fn test_isin_index_is_empty_and_len_report_resolvable_entries_only() {
        // `is_empty` is the caller's cheapest "did the master give us
        // anything?" check, and it must count RESOLVABLE entries — not rows
        // seen, not ambiguous ones. An index built entirely from ambiguous
        // ISINs resolves nothing, and reporting it as non-empty would let a
        // caller proceed into a join that can only fail.
        let empty = build_isin_index(&[]);
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);

        let all_ambiguous = build_isin_index(&[
            row(1, "INE002A01018", "RELIANCE"),
            row(2, "INE002A01018", "RELIANCE"),
        ]);
        assert!(
            all_ambiguous.is_empty(),
            "an index whose only ISIN was excluded as ambiguous resolves \
             nothing and must report empty"
        );
        assert_eq!(all_ambiguous.len(), 0);
        assert_eq!(
            all_ambiguous.ambiguous.len(),
            1,
            "the excluded ISIN is still reported, so the operator sees WHY \
             the index is empty rather than just THAT it is"
        );

        let one = build_isin_index(&[row(2885, "INE002A01018", "RELIANCE")]);
        assert!(!one.is_empty());
        assert_eq!(one.len(), 1);
    }

    #[test]
    fn test_join_constituents_resolves_by_isin_and_names_every_failure() {
        let index = build_isin_index(&[row(2885, "INE002A01018", "RELIANCE")]);
        let out = join_constituents(
            &[
                con("NIFTY 50", "RELIANCE", "INE002A01018"),
                con("NIFTY 50", "GONE", "INE999999999"),
                con("NIFTY 50", "NOISIN", ""),
            ],
            &index,
        );
        assert_eq!(out.resolved.len(), 1);
        assert_eq!(out.resolved[0].security_id, 2885);
        assert_eq!(out.unresolved.len(), 2);
        // Named, not counted — the operator must be able to see WHICH.
        assert!(
            out.unresolved
                .iter()
                .any(|u| u.symbol == "GONE" && u.reason == UnresolvedReason::IsinNotInMaster)
        );
        assert!(
            out.unresolved
                .iter()
                .any(|u| u.symbol == "NOISIN" && u.reason == UnresolvedReason::NoIsin)
        );
    }

    #[test]
    fn test_join_constituents_distinguishes_ambiguous_from_absent() {
        // Both fail, but they are different operator actions: "the master
        // disagrees with itself" vs "this security is not listed".
        let index = build_isin_index(&[
            row(1, "INE002A01018", "RELIANCE"),
            row(2, "INE002A01018", "RELIANCE"),
        ]);
        let out = join_constituents(&[con("NIFTY 50", "RELIANCE", "INE002A01018")], &index);
        assert_eq!(out.unresolved[0].reason, UnresolvedReason::AmbiguousIsin);
    }

    #[test]
    fn test_join_constituents_is_case_insensitive_on_isin() {
        // Vendors drift on case; ISIN is defined uppercase. A case mismatch
        // must not read as "not listed".
        let index = build_isin_index(&[row(2885, "INE002A01018", "RELIANCE")]);
        let out = join_constituents(&[con("NIFTY 50", "reliance", "ine002a01018")], &index);
        assert_eq!(out.resolved.len(), 1, "lowercase ISIN must still resolve");
    }

    #[test]
    fn test_join_constituents_dedups_within_index_keeps_cross_index_membership() {
        // The same security legitimately belongs to many indices. Deduping
        // across indices would destroy the membership data this produces.
        let index = build_isin_index(&[row(2885, "INE002A01018", "RELIANCE")]);
        let out = join_constituents(
            &[
                con("NIFTY 50", "RELIANCE", "INE002A01018"),
                con("NIFTY 50", "RELIANCE", "INE002A01018"),
                con("NIFTY 500", "RELIANCE", "INE002A01018"),
            ],
            &index,
        );
        assert_eq!(
            out.resolved.len(),
            2,
            "one row per (index, security), not one row per security"
        );
    }

    #[test]
    fn test_unresolved_fraction_of_an_empty_join_is_total_failure_not_perfection() {
        // THE false-OK case. A join over zero constituents has resolved
        // nothing; reporting 0.0 would make "nothing was attempted" and "no
        // failures" render identically, and the tolerance gate would PASS a
        // day on which the index list failed to download.
        let empty = JoinOutcome::default();
        assert!(
            (empty.unresolved_fraction() - 1.0).abs() < f64::EPSILON,
            "an empty join must report total failure, not a perfect score"
        );
        assert!(
            empty.unresolved_fraction() > NSE_MEMBERSHIP_TOLERANCE,
            "and it must therefore breach the tolerance gate"
        );
    }

    #[test]
    fn test_unresolved_fraction_matches_the_incident_that_set_the_tolerance() {
        // 5 of 748 = 0.67% — the real 2026-06-08 boot. Under the old 0.5% bar
        // it degraded the ENTIRE universe; under the 2% lock it passes.
        let mut out = JoinOutcome::default();
        for i in 0..743u64 {
            out.resolved.push(ResolvedConstituent {
                index_name: "NIFTY TOTAL MARKET".into(),
                symbol: format!("S{i}"),
                isin: format!("INE{i:09}"),
                security_id: i,
                exchange_segment: ExchangeSegment::NseEquity,
                via_isin: true,
            });
        }
        for i in 0..5u64 {
            out.unresolved.push(Unresolved {
                index_name: "NIFTY TOTAL MARKET".into(),
                symbol: format!("X{i}"),
                isin: format!("INE{i:09}"),
                reason: UnresolvedReason::IsinNotInMaster,
            });
        }
        let f = out.unresolved_fraction();
        assert!(
            (f - 0.006_684_49).abs() < 1e-6,
            "expected the historical 0.67%, got {f}"
        );
        assert!(
            f <= NSE_MEMBERSHIP_TOLERANCE,
            "the 2026-06-08 shape must PASS under the 2% lock — that is why it was raised"
        );
        assert!(
            f > 0.005,
            "and it must still exceed the old 0.5% bar it broke"
        );
    }

    #[test]
    fn test_tolerances_stay_separate() {
        // §31.1 item 4 is explicit that the NSE membership tolerance is
        // deliberately looser than, and separate from, the order-critical F&O
        // dangling guard. A future "tidy-up" that unifies them breaks one.
        assert!(
            (NSE_MEMBERSHIP_TOLERANCE - 0.02).abs() < f64::EPSILON,
            "NSE membership tolerance is locked at 2% (operator 2026-06-08)"
        );
        assert!(
            NSE_MEMBERSHIP_TOLERANCE > MAX_BAD_ROW_FRACTION,
            "the membership tolerance must stay looser than the parse tolerance"
        );
    }

    #[test]
    fn test_isin_check_digit_ok_validates_iso_6166() {
        // Real NSE & international ISINs: RELIANCE, HDFCBANK, BOSCHLTD, STYLAMIND,
        // Apple (digit at index 2), and doubled-5->10 boundary (`INE002A01059`).
        assert!(isin_check_digit_ok("INE002A01018"));
        assert!(isin_check_digit_ok("INE040A01034"));
        assert!(isin_check_digit_ok("INE323A01026"));
        assert!(isin_check_digit_ok("INE239C01020"));
        assert!(isin_check_digit_ok("US0378331005"));
        assert!(isin_check_digit_ok("INE002A01059"));
        // Valid-Luhn bad-shape inputs kill every length/prefix mutant cleanly:
        assert!(!isin_check_digit_ok("INE002A0100")); // len 11, valid Luhn
        assert!(!isin_check_digit_ok("INE002A010182")); // len 13, valid Luhn
        assert!(!isin_check_digit_ok("1NE002A01017")); // bad byte 0, valid Luhn
        assert!(!isin_check_digit_ok("I1E002A01016")); // bad byte 1, valid Luhn
        // Invalid check digit, lowercase, non-digit check, garbage, empty.
        assert!(!isin_check_digit_ok("INE002A01019"));
        assert!(!isin_check_digit_ok("ine002a01018"));
        assert!(!isin_check_digit_ok("INE002A0101X"));
        assert!(!isin_check_digit_ok("INE002-01018"));
        assert!(!isin_check_digit_ok(""));
    }

    #[test]
    fn test_nse_equity_ticker_prefers_underlying_symbol_over_company_name() {
        let mut live = row(2181, "INE323A01034", "BOSCH LIMITED");
        live.underlying_symbol = "BOSCHLTD".to_owned();
        assert_eq!(live.nse_equity_ticker(), "BOSCHLTD");

        let legacy = row(2181, "INE323A01034", "BOSCHLTD");
        assert_eq!(legacy.nse_equity_ticker(), "BOSCHLTD");
    }

    #[test]
    fn test_get_by_symbol_and_is_in_other_series_index_nse_eq_unambiguously() {
        let mut styla = row(18_942, "INE239C01038", "STYLAM INDUSTRIES LTD");
        styla.underlying_symbol = "STYLAMIND".to_owned();
        // Exact duplicate line is tolerated, not ambiguous.
        let styla_dup = styla.clone();
        // Conflicting symbol across 3 rows: ambiguity MUST stay sticky on the 3rd row.
        let conflict_a = row(101, "INE002A01018", "CONFLICT");
        let conflict_b = row(102, "INE040A01034", "CONFLICT");
        let conflict_c = row(103, "INE239C01020", "CONFLICT");
        // Partial conflicts (same id + different isin, OR different id + same isin) MUST poison.
        let same_id_a = row(401, "INE323A01026", "SAMEID");
        let same_id_b = row(401, "INE323A01034", "SAMEID");
        let same_isin_a = row(402, "INE777A01010", "SAMEISIN");
        let same_isin_b = row(403, "INE777A01010", "SAMEISIN");
        // Malformed EQ rows poison regardless of CSV order AND when standalone:
        let zero_after_a = row(201, "INE002A01018", "ZEROPOISON");
        let zero_after_b = row(0, "INE002A01018", "ZEROPOISON");
        let zero_before_a = row(0, "INE002A01018", "ZEROFIRST");
        let zero_before_b = row(203, "INE002A01018", "ZEROFIRST");
        let empty_isin_before_a = row(204, "", "EMPTYISINFIRST");
        let empty_isin_before_b = row(205, "INE002A01018", "EMPTYISINFIRST");
        let only_zero = row(0, "INE002A01018", "ONLYZERO");
        let only_empty_isin = row(206, "", "NOISIN");
        let empty_ticker = row(207, "INE002A01018", "");
        // Non-EQ NSE equity rows: with ISIN -> other_series_isins; empty ISIN -> ignored.
        let mut be_row = row(301, "INE040A01034", "INBEONLY");
        be_row.series = "BE".to_owned();
        let mut be_empty_isin = row(302, "", "INBENOISIN");
        be_empty_isin.series = "BE".to_owned();
        // BSE segment E and NSE segment D rows with unique ISINs must be skipped completely.
        let mut bse_eq = row(500_325, "INE555A01011", "BSEONLY");
        bse_eq.exch_id = "BSE".to_owned();
        let mut nse_fo = row(600_001, "INE666A01015", "NSEFOONLY");
        nse_fo.segment = "D".to_owned();

        let idx = build_isin_index(&[
            styla,
            styla_dup,
            conflict_a,
            conflict_b,
            conflict_c,
            same_id_a,
            same_id_b,
            same_isin_a,
            same_isin_b,
            zero_after_a,
            zero_after_b,
            zero_before_a,
            zero_before_b,
            empty_isin_before_a,
            empty_isin_before_b,
            only_zero,
            only_empty_isin,
            empty_ticker,
            be_row,
            be_empty_isin,
            bse_eq,
            nse_fo,
        ]);

        assert_eq!(
            idx.get_by_symbol("STYLAMIND"),
            Some((18_942, ExchangeSegment::NseEquity, "INE239C01038"))
        );
        for poisoned in [
            "CONFLICT",
            "SAMEID",
            "SAMEISIN",
            "ZEROPOISON",
            "ZEROFIRST",
            "EMPTYISINFIRST",
            "ONLYZERO",
            "NOISIN",
        ] {
            assert_eq!(
                idx.get_by_symbol(poisoned),
                None,
                "{poisoned} must be excluded from symbol fallback"
            );
            assert!(
                idx.ambiguous_symbols.contains(poisoned),
                "{poisoned} must be recorded in ambiguous_symbols"
            );
        }
        assert_eq!(idx.get_by_symbol(""), None);
        assert_eq!(idx.get_by_symbol("INBEONLY"), None);
        assert_eq!(idx.get_by_symbol("BSEONLY"), None);
        assert_eq!(idx.get_by_symbol("NSEFOONLY"), None);
        assert!(idx.is_in_other_series("INE040A01034"));
        assert!(!idx.is_in_other_series(""));
        assert!(!idx.is_in_other_series("INE239C01038"));
        assert!(!idx.is_in_other_series("INE555A01011"));
        assert!(!idx.is_in_other_series("INE666A01015"));
    }

    #[test]
    fn test_regression_stock_split_isin_not_in_master_resolves_via_nse_eq_symbol_and_guards_all_rejects()
     {
        // Real stock-split shape (KMEW 6 Nov, BOSCHLTD 23 Dec, STYLAMIND 8 Jan):
        // Dhan's detailed master already carries the NEW ISIN with ticker in
        // UNDERLYING_SYMBOL and company name in SYMBOL_NAME; NSE index CSVs
        // still carry the OLD valid ISO-6166 ISIN.
        let mut bosch_master = row(2181, "INE323A01034", "BOSCH LIMITED");
        bosch_master.underlying_symbol = "BOSCHLTD".to_owned();
        let mut styla_master = row(18_942, "INE239C01038", "STYLAM INDUSTRIES LTD");
        styla_master.underlying_symbol = "STYLAMIND".to_owned();
        // Stock whose old ISIN lives in NSE series BE while an EQ row shares the name:
        // must NOT cross-match onto EQ.
        let eq_twin = row(701, "INE002A01018", "TWIN");
        let mut be_twin = row(702, "INE040A01034", "TWIN");
        be_twin.series = "BE".to_owned();
        // Ambiguous symbol: two NSE EQ rows for DUPNAME.
        let dup_a = row(801, "INE101A01026", "DUPNAME");
        let dup_b = row(802, "INE917I01010", "DUPNAME");
        // Master row whose own ISIN is ambiguous across two rows:
        let amb_isin_1 = row(901, "INE009A01021", "AMBSYM1");
        let amb_isin_2 = row(902, "INE009A01021", "AMBSYM2");

        let index = build_isin_index(&[
            bosch_master,
            styla_master,
            eq_twin,
            be_twin,
            dup_a,
            dup_b,
            amb_isin_1,
            amb_isin_2,
        ]);

        let out = join_constituents(
            &[
                // 1) Stock-split rollover across two indices -> resolves via EQ symbol fallback!
                con("Nifty Total Market", "boschltd", "INE323A01026"),
                con("Nifty Next 50", "BOSCHLTD", "INE323A01026"),
                // Duplicate old-ISIN row in same index -> deduped cleanly, 1 fallback record per index.
                con("Nifty Next 50", "BOSCHLTD", "INE323A01026"),
                // 2) STYLAMIND in a second index (Microcap 250) BEFORE NTM upgrades, so upgrading
                // NTM MUST remove ONLY NTM's fallback record and leave Microcap 250 untouched.
                con("Nifty Microcap 250", "STYLAMIND", "INE239C01020"),
                // 3) STYLAMIND split (Fri 8 Jan 2027) -> old ISIN first, then new ISIN in same index:
                // primary ISIN MUST win in O(1) and upgrade via_isin to true!
                con("Nifty Total Market", "STYLAMIND", "INE239C01020"),
                con("Nifty Total Market", "STYLAMIND", "INE239C01038"),
                // Duplicate primary-ISIN row after upgrade -> stays via_isin=true with no panic.
                con("Nifty Total Market", "STYLAMIND", "INE239C01038"),
                // 4) Invalid ISO-6166 check digit (typo) -> MUST stay IsinNotInMaster!
                con("Nifty Total Market", "BOSCHLTD", "INE323A01027"),
                // 5) Empty ISIN -> MUST stay NoIsin!
                con("Nifty Total Market", "BOSCHLTD", ""),
                // 6) Constituent ISIN present in NSE BE series -> MUST stay IsinNotInMaster!
                con("Nifty Total Market", "TWIN", "INE040A01034"),
                // 7) Ambiguous symbol in NSE EQ -> MUST stay IsinNotInMaster!
                con("Nifty Total Market", "DUPNAME", "INE323A01026"),
                // 8) Ambiguous constituent ISIN -> MUST stay AmbiguousIsin!
                con("Nifty Total Market", "AMBSYM1", "INE009A01021"),
                // 9) Candidate EQ row's own master ISIN is ambiguous -> MUST stay IsinNotInMaster!
                con("Nifty Total Market", "AMBSYM1", "INE323A01026"),
                // 10) Blank symbol -> MUST stay IsinNotInMaster!
                con("Nifty Total Market", "   ", "INE323A01026"),
            ],
            &index,
        );

        // Resolved rows: BOSCHLTD (NTM, Next 50), STYLAMIND (Microcap 250 via_isin=false, NTM upgraded via_isin=true).
        assert_eq!(out.resolved.len(), 4, "resolved={:?}", out.resolved);
        assert!(
            out.resolved
                .iter()
                .any(|r| r.index_name == "Nifty Total Market"
                    && r.symbol == "BOSCHLTD"
                    && r.isin == "INE323A01034"
                    && r.security_id == 2181
                    && !r.via_isin)
        );
        assert!(out.resolved.iter().any(|r| r.index_name == "Nifty Next 50"
            && r.symbol == "BOSCHLTD"
            && r.isin == "INE323A01034"
            && r.security_id == 2181
            && !r.via_isin));
        assert!(
            out.resolved
                .iter()
                .any(|r| r.index_name == "Nifty Total Market"
                    && r.symbol == "STYLAMIND"
                    && r.isin == "INE239C01038"
                    && r.security_id == 18_942
                    && r.via_isin)
        );
        assert!(
            out.resolved
                .iter()
                .any(|r| r.index_name == "Nifty Microcap 250"
                    && r.symbol == "STYLAMIND"
                    && r.isin == "INE239C01038"
                    && r.security_id == 18_942
                    && !r.via_isin)
        );

        // Exact fallback audit membership: BOSCHLTD (NTM + Next 50) and STYLAMIND (Microcap 250 only;
        // STYLAMIND NTM was upgraded to primary ISIN so its fallback record was removed).
        let fb_keys: Vec<(&str, &str, &str, &str, u64)> = out
            .symbol_fallbacks
            .iter()
            .map(|f| {
                (
                    f.index_name.as_str(),
                    f.symbol.as_str(),
                    f.listed_isin.as_str(),
                    f.master_isin.as_str(),
                    f.security_id,
                )
            })
            .collect();
        assert_eq!(
            fb_keys,
            vec![
                (
                    "Nifty Total Market",
                    "BOSCHLTD",
                    "INE323A01026",
                    "INE323A01034",
                    2181,
                ),
                (
                    "Nifty Next 50",
                    "BOSCHLTD",
                    "INE323A01026",
                    "INE323A01034",
                    2181,
                ),
                (
                    "Nifty Microcap 250",
                    "STYLAMIND",
                    "INE239C01020",
                    "INE239C01038",
                    18_942,
                ),
            ]
        );

        // All 7 reject shapes stay unresolved with their exact reason.
        assert_eq!(out.unresolved.len(), 7, "unresolved={:?}", out.unresolved);
        assert!(
            out.unresolved
                .iter()
                .any(|u| u.isin == "INE323A01027" && u.reason == UnresolvedReason::IsinNotInMaster)
        );
        assert!(
            out.unresolved
                .iter()
                .any(|u| u.isin.is_empty() && u.reason == UnresolvedReason::NoIsin)
        );
        assert!(
            out.unresolved
                .iter()
                .any(|u| u.symbol == "TWIN" && u.reason == UnresolvedReason::IsinNotInMaster)
        );
        assert!(
            out.unresolved
                .iter()
                .any(|u| u.symbol == "DUPNAME" && u.reason == UnresolvedReason::IsinNotInMaster)
        );
        assert!(
            out.unresolved
                .iter()
                .any(|u| u.symbol == "AMBSYM1" && u.reason == UnresolvedReason::AmbiguousIsin)
        );
        assert!(out.unresolved.iter().any(|u| u.symbol == "AMBSYM1"
            && u.isin == "INE323A01026"
            && u.reason == UnresolvedReason::IsinNotInMaster));
        assert!(
            out.unresolved
                .iter()
                .any(|u| u.symbol.is_empty() && u.reason == UnresolvedReason::IsinNotInMaster)
        );
    }
}
