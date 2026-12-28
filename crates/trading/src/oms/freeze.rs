//! Exchange freeze quantity: the biggest quantity one order may carry, and
//! how a bigger one is cut into pieces of whole lots.
//!
//! PURE: no clock, no file, no network. The app reads the operator's files
//! (`tickvault_app::freeze_limits`) and hands the text here. No freeze number
//! is written in this code (the exit-order lockout rule: "operator config
//! only"); a symbol with no row reads [`FreezeLimit::Unknown`], never a guess.
//!
//! # The rule
//!
//! An order above the freeze quantity is rejected by the exchange, so one
//! order carries at most `floor(freeze / lot) x lot` units
//! ([`one_order_max`]): 1,800 at lot 65 is 27 lots, 1,755 units.
//!
//! - A NEW ENTRY above that, not whole lots, or with no known limit is refused
//!   by name ([`entry_refusal`]).
//! - AN EXIT is never refused by this module: [`compute_lot_slices`] cuts it.
//!   When one lot alone is above the freeze it is cut into single lots, and
//!   units that make no whole lot ride on the last piece.
//!
//! # Where this differs from brutex (read for behaviour, no code copied)
//!
//! - brutex `slice_of` returns one lot when a lot is above the freeze and
//!   `max_one_order` returns 0. Here an exit takes the first reading and an
//!   entry the second (refused by name).
//! - brutex reads the earliest stock file for a session BEFORE any file it
//!   holds ("undated"). Here such a day is unknown: an old day's limit is
//!   never read from a later file.
//! - brutex lets the dated index table win over the stock file for an index.
//!   Here the newest effective date wins, and the smaller number wins when two
//!   sources disagree on the same date (a smaller order is always accepted).
//!
//! # Complexity
//!
//! Cold. Parsing and the daily build are O(rows + contracts). At order time:
//! one hash probe on `(security_id, exchange_segment)`, one division, O(1);
//! cutting an exit into k pieces is O(k). Nothing here runs per tick.

use std::collections::{BTreeSet, HashMap};

use chrono::NaiveDate;
use tickvault_common::types::ExchangeSegment;

use super::exit_rules::compute_slices;
use super::types::OmsError;

/// Symbols listed by name in a report before the rest are only counted.
pub const REPORT_NAMES_MAX: usize = 20;

/// One freeze limit from an operator file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreezeRow {
    /// The derivatives segment the limit is for.
    pub segment: ExchangeSegment,
    /// The underlying symbol, trimmed and upper case.
    pub symbol: String,
    /// The first session the limit applies to.
    pub effective_from: NaiveDate,
    /// Freeze quantity in units (not lots), above 0.
    pub units: i64,
}

/// The place of column `name` in a header, compared trimmed and without case.
fn column(head: &[&str], name: &str) -> Option<usize> {
    head.iter()
        .position(|h| clean(h).eq_ignore_ascii_case(name))
}

/// A cell with spaces, quotes and a byte-order mark removed.
fn clean(cell: &str) -> &str {
    cell.trim_matches(|c: char| c.is_whitespace() || c == '"' || c == '\u{feff}')
}

/// Freeze units: a whole number above 0.
fn parse_units(cell: &str) -> Option<i64> {
    clean(cell).parse::<i64>().ok().filter(|u| *u > 0)
}

/// Reads the dated table: tab separated, one row per CHANGE of a limit, with
/// the columns `index` (or `symbol`), `effective_from` (`YYYY-MM-DD`) and
/// `freeze_qty_units`, in any order, other columns ignored. An optional
/// `exchange` column holds `NSE_FNO`, `BSE_FNO`, or `MCX_COMM`; without it
/// every row is `NSE_FNO` (the table's numbers come from NSE circulars).
/// O(rows).
///
/// # Errors
/// A missing column, a malformed row (its line number), or no rows. One bad
/// row refuses the whole file: a table with a hole reads as complete.
pub fn parse_dated_table(text: &str) -> Result<Vec<FreezeRow>, String> {
    let mut lines = text.lines();
    let head: Vec<&str> = lines.next().unwrap_or("").split('\t').collect();
    let symbol_at = column(&head, "index")
        .or_else(|| column(&head, "symbol"))
        .ok_or("no `index` or `symbol` column")?;
    let from_at = column(&head, "effective_from").ok_or("no `effective_from` column")?;
    let units_at = column(&head, "freeze_qty_units").ok_or("no `freeze_qty_units` column")?;
    let exchange_at = column(&head, "exchange");
    let mut out = Vec::new();
    for (i, line) in lines.enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let cells: Vec<&str> = line.split('\t').collect();
        let cell = |at: usize| cells.get(at).map_or("", |c| clean(c));
        let bad = |what: &str| format!("line {}: bad {what}", i + 2);
        let symbol = cell(symbol_at).to_ascii_uppercase();
        if symbol.is_empty() {
            return Err(bad("symbol"));
        }
        let segment = match exchange_at.map(cell) {
            None | Some("NSE_FNO") => ExchangeSegment::NseFno,
            Some("BSE_FNO") => ExchangeSegment::BseFno,
            Some("MCX_COMM") => ExchangeSegment::McxComm,
            Some(_) => return Err(bad("exchange (want NSE_FNO, BSE_FNO, or MCX_COMM)")),
        };
        out.push(FreezeRow {
            segment,
            symbol,
            effective_from: NaiveDate::parse_from_str(cell(from_at), "%Y-%m-%d")
                .map_err(|_| bad("effective_from (want YYYY-MM-DD)"))?,
            units: parse_units(cell(units_at)).ok_or_else(|| bad("freeze_qty_units"))?,
        });
    }
    if out.is_empty() {
        return Err("no rows".to_owned());
    }
    Ok(out)
}

/// Reads NSE's quantity freeze file (`qtyfreeze.csv`: comma separated, with
/// `SYMBOL` and `VOL_FRZ_QTY` columns). The file carries no date, so the
/// caller gives the first session it applies to. Every row is `NSE_FNO`.
/// O(rows).
///
/// # Errors
/// Not that file, a malformed row (its line number), or no rows.
pub fn parse_qtyfreeze_csv(
    text: &str,
    effective_from: NaiveDate,
) -> Result<Vec<FreezeRow>, String> {
    let mut lines = text.lines();
    let head: Vec<&str> = lines.next().unwrap_or("").split(',').collect();
    let symbol_at = column(&head, "SYMBOL").ok_or("no `SYMBOL` column")?;
    let units_at = column(&head, "VOL_FRZ_QTY").ok_or("no `VOL_FRZ_QTY` column")?;
    let mut out = Vec::new();
    for (i, line) in lines.enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let cells: Vec<&str> = line.split(',').collect();
        let symbol = cells
            .get(symbol_at)
            .map_or("", |c| clean(c))
            .to_ascii_uppercase();
        let units = cells.get(units_at).and_then(|c| parse_units(c));
        let (false, Some(units)) = (symbol.is_empty(), units) else {
            return Err(format!("line {}: bad symbol or quantity", i + 2));
        };
        out.push(FreezeRow {
            segment: ExchangeSegment::NseFno,
            symbol,
            effective_from,
            units,
        });
    }
    if out.is_empty() {
        return Err("no rows".to_owned());
    }
    Ok(out)
}

/// The dated limits of every symbol, per derivatives segment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FreezeTable {
    /// Segment, then symbol, then rows ascending by date, one per date.
    by: HashMap<ExchangeSegment, HashMap<String, Vec<(NaiveDate, i64)>>>,
    /// Dates on which two sources gave the same symbol different numbers.
    conflicts: usize,
}

impl FreezeTable {
    /// Builds the table from every source's rows, in any order: the result
    /// does not depend on it. Two different numbers for one symbol on one date
    /// keep the SMALLER and count a conflict. O(rows log rows).
    #[must_use]
    pub fn from_rows(rows: impl IntoIterator<Item = FreezeRow>) -> Self {
        let mut t = Self::default();
        for r in rows {
            t.by.entry(r.segment)
                .or_default()
                .entry(r.symbol)
                .or_default()
                .push((r.effective_from, r.units));
        }
        for v in t.by.values_mut().flat_map(HashMap::values_mut) {
            // Ascending by date, then by units, so the first of a date is the
            // smallest.
            v.sort_unstable();
            v.dedup();
            let distinct = v.len();
            v.dedup_by_key(|(day, _)| *day);
            t.conflicts += distinct - v.len();
        }
        t
    }

    /// The limit of `symbol` on session `day`: the newest row effective on or
    /// before it. `None` before the first row. O(log rows of the symbol).
    #[must_use]
    pub fn units(&self, segment: ExchangeSegment, symbol: &str, day: NaiveDate) -> Option<i64> {
        let rows = self.by.get(&segment)?.get(symbol)?;
        let n = rows.partition_point(|(from, _)| *from <= day);
        rows.get(n.checked_sub(1)?).map(|(_, units)| *units)
    }

    /// The newest effective date on or before `day` over every symbol, which
    /// is how fresh the operator's files are. O(symbols x log rows).
    #[must_use]
    pub fn newest_from(&self, day: NaiveDate) -> Option<NaiveDate> {
        self.by
            .values()
            .flat_map(HashMap::values)
            .filter_map(|v| {
                let n = v.partition_point(|(from, _)| *from <= day);
                v.get(n.checked_sub(1)?).map(|(from, _)| *from)
            })
            .max()
    }

    /// Symbols whose limit on `day` differs from the one on `earlier`, as
    /// `SYMBOL old->new`, sorted. O(symbols x log rows).
    #[must_use]
    pub fn changes_between(&self, earlier: NaiveDate, day: NaiveDate) -> Vec<String> {
        let mut out = Vec::new();
        for (segment, symbols) in &self.by {
            for symbol in symbols.keys() {
                let was = self.units(*segment, symbol, earlier);
                let is = self.units(*segment, symbol, day);
                if let (Some(was), Some(is)) = (was, is)
                    && was != is
                {
                    out.push(format!("{symbol} {was}->{is}"));
                }
            }
        }
        out.sort_unstable();
        out
    }

    /// Same symbol, same date, different numbers. O(1).
    #[must_use]
    pub const fn conflicts(&self) -> usize {
        self.conflicts
    }
}

/// One tradable contract of the day, as the build needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContractRef<'a> {
    pub security_id: u64,
    pub segment: ExchangeSegment,
    /// The underlying symbol as the broker's master spells it.
    pub symbol: &'a str,
    pub lot_size: u32,
}

/// What is known about one instrument's freeze limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreezeLimit {
    /// A cash or index instrument: the F&O freeze quantity does not apply.
    NotADerivative,
    /// A derivative with no limit on file for the day.
    Unknown,
    /// The freeze quantity, units.
    Units(i64),
}

/// The day's freeze limit of every contract, keyed on the instrument
/// `(security_id, exchange_segment)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreezeBook {
    day: NaiveDate,
    limits: HashMap<(u64, ExchangeSegment), i64>,
}

/// What the daily build found, for the log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildReport {
    /// Derivative contracts seen.
    pub contracts: usize,
    /// Of them, contracts with a limit.
    pub covered: usize,
    /// Underlyings with no limit, sorted, at most [`REPORT_NAMES_MAX`].
    pub unknown_symbols: Vec<String>,
    /// How many underlyings have no limit.
    pub unknown_total: usize,
    /// Underlyings whose single lot is above the freeze quantity, sorted, at
    /// most [`REPORT_NAMES_MAX`].
    pub lot_above_freeze: Vec<String>,
}

impl FreezeBook {
    /// A book that knows nothing yet, so every derivative reads
    /// [`FreezeLimit::Unknown`] (new entries refused, exits still sent). O(1).
    #[must_use]
    pub fn empty(day: NaiveDate) -> Self {
        Self {
            day,
            limits: HashMap::new(),
        }
    }

    /// The day's book from the table and the day's contracts. An id listed
    /// twice for the same segment keeps the smaller limit. O(contracts).
    #[must_use]
    pub fn build<'a>(
        table: &FreezeTable,
        day: NaiveDate,
        contracts: impl IntoIterator<Item = ContractRef<'a>>,
    ) -> (Self, BuildReport) {
        let mut book = Self::empty(day);
        let mut report = BuildReport::default();
        let mut unknown: BTreeSet<String> = BTreeSet::new();
        let mut above: BTreeSet<String> = BTreeSet::new();
        for c in contracts {
            if !is_derivative(c.segment) {
                continue;
            }
            report.contracts += 1;
            let symbol = c.symbol.trim().to_ascii_uppercase();
            let Some(units) = table.units(c.segment, &symbol, day) else {
                unknown.insert(symbol);
                continue;
            };
            report.covered += 1;
            if units < i64::from(c.lot_size) {
                above.insert(symbol);
            }
            book.limits
                .entry((c.security_id, c.segment))
                .and_modify(|u| *u = (*u).min(units))
                .or_insert(units);
        }
        report.unknown_total = unknown.len();
        report.unknown_symbols = unknown.into_iter().take(REPORT_NAMES_MAX).collect();
        report.lot_above_freeze = above.into_iter().take(REPORT_NAMES_MAX).collect();
        (book, report)
    }

    /// The day this book is for. O(1).
    #[must_use]
    pub const fn day(&self) -> NaiveDate {
        self.day
    }

    /// What is known about the instrument. One hash probe, O(1).
    #[must_use]
    pub fn limit(&self, security_id: u64, segment: ExchangeSegment) -> FreezeLimit {
        if !is_derivative(segment) {
            return FreezeLimit::NotADerivative;
        }
        self.limits
            .get(&(security_id, segment))
            .map_or(FreezeLimit::Unknown, |u| FreezeLimit::Units(*u))
    }
}

/// Whether the segment trades derivatives. O(1).
const fn is_derivative(segment: ExchangeSegment) -> bool {
    match segment {
        ExchangeSegment::IdxI | ExchangeSegment::NseEquity | ExchangeSegment::BseEquity => false,
        ExchangeSegment::NseFno
        | ExchangeSegment::NseCurrency
        | ExchangeSegment::McxComm
        | ExchangeSegment::BseCurrency
        | ExchangeSegment::BseFno => true,
    }
}

/// The most units one order may carry: `floor(freeze / lot) x lot`, 0 when a
/// single lot is above the freeze. A lot below 1 reads as 1. O(1).
#[must_use]
pub const fn one_order_max(freeze: i64, lot: i64) -> i64 {
    let lot = if lot < 1 { 1 } else { lot };
    if freeze < lot {
        0
    } else {
        // At most `freeze`, so it cannot overflow.
        (freeze / lot) * lot
    }
}

/// The piece size an exit is cut to: [`one_order_max`], or one lot when a
/// single lot is above the freeze (an exit is never refused for its size).
/// Never below 1. O(1).
#[must_use]
pub const fn exit_piece_units(freeze: i64, lot: i64) -> i64 {
    let max = one_order_max(freeze, lot);
    if max > 0 {
        max
    } else if lot < 1 {
        1
    } else {
        lot
    }
}

/// Cuts `quantity` into orders of whole lots, each at most
/// [`exit_piece_units`]. Units that make no whole lot ride on the last piece,
/// so the pieces always add up. O(pieces).
///
/// # Errors
/// `RiskRejected` for a freeze limit or quantity at or below 0, or for more
/// than [`super::exit_rules::MAX_ORDER_SLICES`] pieces.
pub fn compute_lot_slices(quantity: i64, freeze: i64, lot: i64) -> Result<Vec<i64>, OmsError> {
    let piece = if freeze <= 0 {
        // Left to `compute_slices`, which refuses it by name.
        freeze
    } else {
        exit_piece_units(freeze, lot)
    };
    compute_slices(quantity, piece)
}

/// Why a NEW ENTRY of `quantity` units may not go out as one order, or `None`
/// when it may. Never asked for an exit. The text before the first `;` names
/// the reason; the rest is the figures. O(1).
#[must_use]
pub fn entry_refusal(limit: FreezeLimit, quantity: i64, lot: i64) -> Option<String> {
    if quantity <= 0 {
        return Some(format!(
            "non_positive_quantity;qty={quantity};lot={}",
            lot.max(1)
        ));
    }
    let freeze = match limit {
        FreezeLimit::NotADerivative => return None,
        FreezeLimit::Unknown => return Some("freeze_limit_unknown".to_owned()),
        FreezeLimit::Units(u) => u,
    };
    let lot = lot.max(1);
    let max = one_order_max(freeze, lot);
    let name = if max == 0 {
        "freeze_below_one_lot"
    } else if quantity % lot != 0 {
        "not_whole_lots"
    } else if quantity > max {
        "above_freeze_limit"
    } else {
        return None;
    };
    Some(format!(
        "{name};qty={quantity};one_order_max={max};freeze={freeze};lot={lot}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").expect("test date")
    }

    fn row(symbol: &str, from: &str, units: i64) -> FreezeRow {
        FreezeRow {
            segment: ExchangeSegment::NseFno,
            symbol: symbol.to_owned(),
            effective_from: d(from),
            units,
        }
    }

    #[test]
    fn test_parse_dated_table_reads_columns_by_name() {
        let text = "index\teffective_from\tfreeze_qty_units\tcircular_number\n\
                    NIFTY\t2026-01-05\t700\tA\n\n nifty \t2026-02-02\t300\tB\n";
        let rows = parse_dated_table(text).expect("rows");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1], row("NIFTY", "2026-02-02", 300));
        // Any order, and the exchange column when it is there.
        let text = "freeze_qty_units\texchange\teffective_from\tsymbol\n\
                    40\tBSE_FNO\t2026-01-05\tSENSEX\n";
        let rows = parse_dated_table(text).expect("rows");
        assert_eq!(rows[0].segment, ExchangeSegment::BseFno);
        assert_eq!(rows[0].units, 40);
    }

    #[test]
    fn test_parse_dated_table_refuses_anything_malformed() {
        for (text, want) in [
            ("", "no `index`"),
            ("index\teffective_from\n", "no `freeze_qty_units`"),
            ("index\teffective_from\tfreeze_qty_units\n", "no rows"),
            (
                "index\teffective_from\tfreeze_qty_units\nX\t05-01-2026\t9\n",
                "line 2: bad effective_from",
            ),
            (
                "index\teffective_from\tfreeze_qty_units\nX\t2026-01-05\t0\n",
                "line 2: bad freeze_qty_units",
            ),
            (
                "index\teffective_from\tfreeze_qty_units\nX\t2026-01-05\n",
                "line 2: bad freeze_qty_units",
            ),
            (
                "index\teffective_from\tfreeze_qty_units\n\t2026-01-05\t9\n",
                "line 2: bad symbol",
            ),
            (
                "index\teffective_from\tfreeze_qty_units\texchange\nX\t2026-01-05\t9\tMCX\n",
                "line 2: bad exchange",
            ),
        ] {
            let err = parse_dated_table(text).expect_err(text);
            assert!(err.contains(want), "{err} for {text:?}");
        }
    }

    #[test]
    fn test_parse_qtyfreeze_csv_reads_nse_padding_and_refuses_other_files() {
        let text = "S.No.,SYMBOL    ,VOL_FRZ_QTY    \n1    ,NIFTY     ,300 \n2,M&M,\"2400\"\n";
        let rows = parse_qtyfreeze_csv(text, d("2026-03-02")).expect("rows");
        assert_eq!(rows[0], row("NIFTY", "2026-03-02", 300));
        assert_eq!(rows[1], row("M&M", "2026-03-02", 2_400));
        for bad in [
            "<html>404</html>",
            "SYMBOL,VOL_FRZ_QTY\n",
            "SYMBOL,VOL_FRZ_QTY\nX,abc\n",
            "SYMBOL,VOL_FRZ_QTY\nX,-5\n",
            "SYMBOL,VOL_FRZ_QTY\n,5\n",
        ] {
            assert!(parse_qtyfreeze_csv(bad, d("2026-03-02")).is_err(), "{bad}");
        }
    }

    #[test]
    fn test_from_rows_dates_newest_from_changes_between_and_conflicts() {
        let t = FreezeTable::from_rows([
            row("NIFTY", "2026-02-02", 300),
            row("NIFTY", "2026-01-05", 700),
            row("SBIN", "2026-01-05", 9_000),
            row("SBIN", "2026-01-05", 8_000),
            row("SBIN", "2026-01-05", 8_000),
        ]);
        let nse = ExchangeSegment::NseFno;
        assert_eq!(t.units(nse, "NIFTY", d("2026-01-04")), None, "before all");
        assert_eq!(t.units(nse, "NIFTY", d("2026-01-05")), Some(700));
        assert_eq!(t.units(nse, "NIFTY", d("2026-02-01")), Some(700));
        assert_eq!(t.units(nse, "NIFTY", d("2026-02-02")), Some(300));
        // Another exchange's contract of the same name has no limit.
        assert_eq!(
            t.units(ExchangeSegment::BseFno, "NIFTY", d("2026-02-02")),
            None
        );
        // Two numbers for one date: the smaller, counted once.
        assert_eq!(t.units(nse, "SBIN", d("2026-02-02")), Some(8_000));
        assert_eq!(t.conflicts(), 1);
        assert_eq!(t.newest_from(d("2026-01-31")), Some(d("2026-01-05")));
        assert_eq!(t.newest_from(d("2026-03-31")), Some(d("2026-02-02")));
        assert_eq!(t.newest_from(d("2025-03-31")), None);
        assert_eq!(
            t.changes_between(d("2026-01-30"), d("2026-02-02")),
            vec!["NIFTY 700->300".to_owned()]
        );
        assert!(
            t.changes_between(d("2026-02-02"), d("2026-02-03"))
                .is_empty()
        );
    }

    #[test]
    fn test_build_limit_and_day_key_on_id_and_segment() {
        let t = FreezeTable::from_rows([
            row("NIFTY", "2026-01-05", 700),
            row("TINY", "2026-01-05", 10),
        ]);
        let day = d("2026-01-06");
        let c = |security_id, segment, symbol, lot_size| ContractRef {
            security_id,
            segment,
            symbol,
            lot_size,
        };
        let (book, report) = FreezeBook::build(
            &t,
            day,
            [
                c(27, ExchangeSegment::NseFno, "nifty", 65),
                c(27, ExchangeSegment::BseFno, "SENSEX", 20),
                c(27, ExchangeSegment::NseEquity, "NIFTY", 1),
                c(28, ExchangeSegment::NseFno, "NEWNAME", 100),
                c(29, ExchangeSegment::NseFno, "TINY", 50),
            ],
        );
        assert_eq!(book.day(), day);
        assert_eq!(
            book.limit(27, ExchangeSegment::NseFno),
            FreezeLimit::Units(700)
        );
        assert_eq!(
            book.limit(27, ExchangeSegment::BseFno),
            FreezeLimit::Unknown
        );
        assert_eq!(
            book.limit(27, ExchangeSegment::NseEquity),
            FreezeLimit::NotADerivative
        );
        assert_eq!(report.contracts, 4);
        assert_eq!(report.covered, 2);
        assert_eq!(report.unknown_symbols, vec!["NEWNAME", "SENSEX"]);
        assert_eq!(report.unknown_total, 2);
        assert_eq!(report.lot_above_freeze, vec!["TINY"]);
        // An empty book knows no derivative.
        assert_eq!(
            FreezeBook::empty(day).limit(27, ExchangeSegment::NseFno),
            FreezeLimit::Unknown
        );
    }

    #[test]
    fn test_one_order_max_and_exit_piece_units_boundaries() {
        assert_eq!(one_order_max(1_800, 65), 1_755);
        assert_eq!(one_order_max(65, 65), 65);
        assert_eq!(one_order_max(64, 65), 0);
        assert_eq!(one_order_max(0, 65), 0);
        assert_eq!(one_order_max(-5, 0), 0);
        assert_eq!(one_order_max(7, 0), 7);
        assert_eq!(one_order_max(i64::MAX, 1), i64::MAX);
        assert_eq!(exit_piece_units(1_800, 65), 1_755);
        assert_eq!(exit_piece_units(64, 65), 65, "one lot, never refused");
        assert_eq!(exit_piece_units(0, 0), 1);
    }

    /// The requirement's own case: 50 lots of 65 at a freeze of 1,800 was cut
    /// 1,800 + 1,450, which books 27 + 22 = 49 whole lots and leaves one open.
    #[test]
    fn test_compute_lot_slices_keeps_every_piece_whole_lots() {
        assert_eq!(
            compute_lot_slices(3_250, 1_800, 65).ok(),
            Some(vec![1_755, 1_495])
        );
        assert_eq!(compute_lot_slices(65, 1_800, 65).ok(), Some(vec![65]));
        assert_eq!(compute_lot_slices(130, 64, 65).ok(), Some(vec![65, 65]));
        assert_eq!(compute_lot_slices(100, 70, 65).ok(), Some(vec![65, 35]));
        for (q, f) in [(0, 10), (-1, 10), (10, 0), (10, -1), (i64::MAX, 1)] {
            assert!(
                matches!(
                    compute_lot_slices(q, f, 1),
                    Err(OmsError::RiskRejected { .. })
                ),
                "{q} at {f}"
            );
        }
    }

    #[test]
    fn test_entry_refusal_names_each_reason() {
        assert_eq!(entry_refusal(FreezeLimit::NotADerivative, 1, 1), None);
        assert_eq!(entry_refusal(FreezeLimit::Units(1_800), 1_755, 65), None);
        for (limit, qty, lot, want) in [
            (FreezeLimit::Unknown, 65, 65, "freeze_limit_unknown"),
            (FreezeLimit::Units(64), 65, 65, "freeze_below_one_lot"),
            (FreezeLimit::Units(1_800), 100, 65, "not_whole_lots"),
            (FreezeLimit::Units(1_800), 1_820, 65, "above_freeze_limit"),
        ] {
            let got = entry_refusal(limit, qty, lot).expect("refused");
            assert_eq!(got.split(';').next(), Some(want), "{got}");
        }
        let text = entry_refusal(FreezeLimit::Units(1_800), 3_250, 65).expect("refused");
        assert_eq!(
            text,
            "above_freeze_limit;qty=3250;one_order_max=1755;freeze=1800;lot=65"
        );
    }

    proptest! {
        /// Any whole-lot quantity: the pieces add up, each is whole lots, and
        /// none is above the freeze unless a single lot already is.
        #[test]
        fn proptest_compute_lot_slices_adds_up_in_whole_lots(
            lots in 1_i64..900,
            lot in 1_i64..10_000,
            freeze in 1_i64..200_000,
        ) {
            let qty = lots * lot;
            let pieces = compute_lot_slices(qty, freeze, lot).expect("under the piece cap");
            prop_assert_eq!(pieces.iter().sum::<i64>(), qty);
            for p in pieces {
                prop_assert!(p > 0 && p % lot == 0);
                prop_assert!(p <= freeze.max(lot));
            }
        }

        /// An entry that is let through fits one order the exchange takes; an
        /// exit of the same size is then never cut.
        #[test]
        fn proptest_entry_refusal_agrees_with_the_cut(
            qty in 1_i64..50_000,
            lot in 1_i64..2_000,
            freeze in 1_i64..50_000,
        ) {
            if entry_refusal(FreezeLimit::Units(freeze), qty, lot).is_none() {
                prop_assert!(qty <= freeze && qty % lot == 0);
                prop_assert_eq!(compute_lot_slices(qty, freeze, lot).expect("one"), vec![qty]);
            }
        }

        /// No input makes the arithmetic panic.
        #[test]
        fn proptest_total_on_any_input(q: i64, f: i64, l: i64) {
            let _one = one_order_max(f, l);
            prop_assert!(exit_piece_units(f, l) >= 1);
            let _refusal = entry_refusal(FreezeLimit::Units(f), q, l);
            let _cut = compute_lot_slices(q, f, l);
        }

        /// The table does not depend on the order files were read in.
        #[test]
        fn proptest_from_rows_ignores_order(
            rows in proptest::collection::vec((0_u8..3, 1_u32..28, 1_i64..5), 1..20)
        ) {
            let make = |v: &[(u8, u32, i64)]| FreezeTable::from_rows(v.iter().map(|(s, day, u)| {
                FreezeRow {
                    segment: ExchangeSegment::NseFno,
                    symbol: format!("S{s}"),
                    effective_from: NaiveDate::from_ymd_opt(2026, 1, *day).expect("day"),
                    units: *u,
                }
            }));
            let mut back = rows.clone();
            back.reverse();
            prop_assert_eq!(make(&rows), make(&back));
        }
    }

    #[test]
    fn test_wave42_entry_refusal_rejects_non_positive_quantity() {
        for qty in [0_i64, -1, -75, i64::MIN] {
            for limit in [
                FreezeLimit::Units(1_800),
                FreezeLimit::NotADerivative,
                FreezeLimit::Unknown,
            ] {
                let reason = entry_refusal(limit, qty, 75)
                    .expect("non-positive quantity must always be refused");
                assert!(
                    reason.contains("non_positive_quantity"),
                    "expected non_positive_quantity for qty={qty}, limit={limit:?}, got {reason}"
                );
            }
        }
        assert!(entry_refusal(FreezeLimit::Units(1_800), 75, 75).is_none());
        assert!(entry_refusal(FreezeLimit::NotADerivative, 75, 75).is_none());
    }

    #[test]
    fn test_wave48_parse_dated_table_accepts_mcx_comm_and_builds_freeze_book() {
        let text = "symbol\teffective_from\tfreeze_qty_units\texchange\n\
                    GOLDM\t2026-01-05\t100\tMCX_COMM\n\
                    CRUDEOILM\t2026-02-01\t1000\tMCX_COMM\n\
                    NIFTY\t2026-01-05\t1800\tNSE_FNO\n\
                    SENSEX\t2026-01-05\t1000\tBSE_FNO\n";
        let rows = parse_dated_table(text).expect("MCX_COMM rows must parse");
        assert_eq!(rows.len(), 4);
        assert_eq!(
            rows[0],
            FreezeRow {
                segment: ExchangeSegment::McxComm,
                symbol: "GOLDM".to_owned(),
                effective_from: d("2026-01-05"),
                units: 100,
            }
        );
        assert_eq!(rows[1].segment, ExchangeSegment::McxComm);
        assert_eq!(rows[1].symbol, "CRUDEOILM");
        assert_eq!(rows[1].units, 1_000);
        assert_eq!(rows[2].segment, ExchangeSegment::NseFno);
        assert_eq!(rows[3].segment, ExchangeSegment::BseFno);

        // Build FreezeTable + FreezeBook and verify MCX_COMM isolation from NSE_FNO/BSE_FNO.
        let table = FreezeTable::from_rows(rows);
        let day = d("2026-02-15");
        assert_eq!(
            table.units(ExchangeSegment::McxComm, "GOLDM", day),
            Some(100)
        );
        assert_eq!(table.units(ExchangeSegment::NseFno, "GOLDM", day), None);
        let (book, report) = FreezeBook::build(
            &table,
            day,
            [
                ContractRef {
                    security_id: 400_001,
                    segment: ExchangeSegment::McxComm,
                    symbol: "goldm",
                    lot_size: 10,
                },
                ContractRef {
                    security_id: 400_001,
                    segment: ExchangeSegment::NseFno,
                    symbol: "GOLDM",
                    lot_size: 10,
                },
            ],
        );
        assert_eq!(
            book.limit(400_001, ExchangeSegment::McxComm),
            FreezeLimit::Units(100)
        );
        assert_eq!(
            book.limit(400_001, ExchangeSegment::NseFno),
            FreezeLimit::Unknown
        );
        assert_eq!(report.contracts, 2);
        assert_eq!(report.covered, 1);
        assert_eq!(
            entry_refusal(book.limit(400_001, ExchangeSegment::McxComm), 100, 10),
            None
        );
        assert!(
            entry_refusal(book.limit(400_001, ExchangeSegment::McxComm), 110, 10)
                .is_some_and(|r| r.starts_with("above_freeze_limit;"))
        );

        // Bare "MCX" (without _COMM) must still be rejected with updated guidance.
        let err = parse_dated_table(
            "symbol\teffective_from\tfreeze_qty_units\texchange\nGOLDM\t2026-01-05\t100\tMCX\n",
        )
        .expect_err("bare MCX must remain invalid");
        assert!(err.contains("line 2: bad exchange"));
        assert!(err.contains("MCX_COMM"));
    }
}
