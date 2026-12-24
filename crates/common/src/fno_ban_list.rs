//! NSE's daily F&O ban list: the file, and the saved record of one day.
//!
//! While a stock is in the F&O ban period no one may open a new position in
//! its futures or options; positions already open may only be reduced. NSE
//! names the banned stocks in one small file per trade date,
//! `fo_secban_DDMMYYYY.csv`: a first line
//! `Securities in Ban For Trade Date DD-MON-YYYY:` and then `n,SYMBOL` rows.
//! The folder, the file name and that layout are taken from the header of
//! brutex's published reader (`crates/spikefade/src/ban.rs`), whose behaviour
//! this module matches except where noted. No code is shared.
//!
//! # Where this is stricter than brutex
//!
//! | Case | brutex | here |
//! |---|---|---|
//! | the date inside is not the file's day | not checked | refused |
//! | a first line with no rows and no `NIL` | "nobody is banned" | refused: a file cut after line 1 looks the same |
//! | row numbers with a gap or a repeat | not checked | refused: rows are missing |
//! | a day with no file | allowed, counted | unknown (the caller refuses entries) |
//!
//! # Honest limits
//!
//! - How NSE writes a day with no banned stock was not seen from here. A
//!   `NIL` on the first line or on a row of its own reads as "none banned"; a
//!   bare first line does not. If NSE sends a bare first line on such days,
//!   they read as unknown, never as clear.
//! - A file cut exactly between two rows cannot be told from a shorter list
//!   by its text. The download checks the length the server declared.
//!
//! Pure: no clock, no file, no network. O(bytes) per file, at most
//! [`MAX_BAN_FILE_BYTES`]; once per new file, never per tick or per order.

use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};

/// NSE's folder of dated ban lists, as named in brutex's reader
/// (`ban.rs` header: nsearchives `/archives/fo/sec_ban/`). The default of
/// `[fno_ban] base_url`. NOT tested from this repository or from the box.
pub const FNO_BAN_LIST_BASE_URL: &str = "https://nsearchives.nseindia.com/archives/fo/sec_ban"; // APPROVED: public static file location, config default

/// Largest file accepted. The list is a few dozen short rows.
pub const MAX_BAN_FILE_BYTES: usize = 64 * 1024;
/// Most rows accepted (the F&O segment holds about 220 stocks).
pub const MAX_BAN_ROWS: usize = 500;
/// Longest symbol accepted.
const MAX_SYMBOL_BYTES: usize = 32;

/// File name prefix of the saved day record; the full name is
/// `<prefix><YYYY-MM-DD>.json` in the instrument artifact folder.
pub const FNO_BAN_RECORD_PREFIX: &str = "fno-ban-list-";
/// Layout version of [`BanDayRecord`].
pub const FNO_BAN_RECORD_SCHEMA: u32 = 1;
/// Largest day record read back.
pub const MAX_BAN_RECORD_BYTES: u64 = 2 * 1024 * 1024;

const MONTHS: [&str; 12] = [
    "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
];

/// Why a file is not a usable ban list for the day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BanListError {
    /// Over [`MAX_BAN_FILE_BYTES`].
    TooLarge(usize),
    /// The first line is not NSE's ban list header (a web page, for example).
    NotABanList,
    /// The header holds no readable `DD-MON-YYYY` date.
    NoTradeDate,
    /// The date inside is another day's.
    WrongDate(NaiveDate),
    /// A header, no rows and no `NIL`: empty or cut, so not trusted.
    NoRowsAndNoNil,
    /// `NIL` together with rows.
    NilWithRows,
    /// Line `n` is not `number,SYMBOL`.
    BadRow(usize),
    /// Line `n` does not carry the next row number: a row is missing.
    RowNumberGap(usize),
    /// The same symbol twice.
    DuplicateSymbol(String),
    /// More than [`MAX_BAN_ROWS`] rows.
    TooManyRows,
}

impl std::fmt::Display for BanListError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge(n) => write!(f, "the file is too large ({n} bytes)"),
            Self::NotABanList => write!(f, "the file is not NSE's F&O ban list"),
            Self::NoTradeDate => write!(f, "the first line has no readable trade date"),
            Self::WrongDate(d) => write!(f, "the list inside is for {d}, not today"),
            Self::NoRowsAndNoNil => {
                write!(
                    f,
                    "the list has no rows and does not say NIL (empty or cut)"
                )
            }
            Self::NilWithRows => write!(f, "the list says NIL and also names stocks"),
            Self::BadRow(n) => write!(f, "line {n} is not a numbered stock"),
            Self::RowNumberGap(n) => write!(f, "line {n} skips or repeats a row number"),
            Self::DuplicateSymbol(s) => write!(f, "{s} is listed twice"),
            Self::TooManyRows => write!(f, "the list has too many rows"),
        }
    }
}

impl std::error::Error for BanListError {}

/// The one name form both sides are compared in: trimmed, upper case. NSE and
/// Dhan both use the exchange ticker, so nothing else is rewritten; a name
/// that still differs is reported, never guessed.
#[must_use]
pub fn normalise_symbol(raw: &str) -> String {
    raw.trim().to_ascii_uppercase()
}

/// NSE's file name for `day`: `fo_secban_DDMMYYYY.csv`.
#[must_use]
pub fn ban_file_name(day: NaiveDate) -> String {
    format!(
        "fo_secban_{:02}{:02}{:04}.csv",
        day.day(),
        day.month(),
        day.year()
    )
}

/// `<FNO_BAN_RECORD_PREFIX><YYYY-MM-DD>.json`.
#[must_use]
pub fn ban_record_file_name(day: NaiveDate) -> String {
    format!("{FNO_BAN_RECORD_PREFIX}{}.json", day.format("%Y-%m-%d"))
}

fn parse_trade_date(token: &str) -> Option<NaiveDate> {
    let mut parts = token.split('-');
    let (d, m, y) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || y.len() != 4 {
        return None;
    }
    let month = MONTHS.iter().position(|n| m.eq_ignore_ascii_case(n))? + 1;
    NaiveDate::from_ymd_opt(y.parse().ok()?, u32::try_from(month).ok()?, d.parse().ok()?)
}

fn clean(line: &str) -> &str {
    line.trim_matches(|c: char| c.is_whitespace() || c == '"')
}

/// Reads the header line. `Ok(true)` when it also says `NIL`.
fn parse_header(line: &str, expected: NaiveDate) -> Result<bool, BanListError> {
    let head = clean(line);
    let lower = head.to_ascii_lowercase();
    if !lower.starts_with("securities in ban") {
        return Err(BanListError::NotABanList);
    }
    const MARK: &str = "trade date";
    let rest = lower
        .find(MARK)
        .and_then(|at| head.get(at + MARK.len()..))
        .ok_or(BanListError::NoTradeDate)?;
    let is_gap = |c: char| c.is_whitespace() || matches!(c, ':' | ',' | '"');
    let rest = rest.trim_start_matches(is_gap);
    let end = rest.find(is_gap).unwrap_or(rest.len());
    let (token, tail) = rest.split_at(end);
    let inside = parse_trade_date(token).ok_or(BanListError::NoTradeDate)?;
    if inside != expected {
        return Err(BanListError::WrongDate(inside));
    }
    let tail = tail.trim_matches(is_gap);
    if tail.is_empty() {
        Ok(false)
    } else if tail.eq_ignore_ascii_case("NIL") {
        Ok(true)
    } else {
        Err(BanListError::NotABanList)
    }
}

/// Parses NSE's ban list for `expected`: the banned symbols in the file's
/// order, normalised; empty only when the file itself says `NIL`. Every other
/// doubt is an error, so "nobody is banned" is never read out of a broken
/// file. O(bytes).
///
/// # Errors
/// [`BanListError`], naming what is wrong.
pub fn parse_ban_csv(text: &str, expected: NaiveDate) -> Result<Vec<String>, BanListError> {
    if text.len() > MAX_BAN_FILE_BYTES {
        return Err(BanListError::TooLarge(text.len()));
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text
        .lines()
        .enumerate()
        .map(|(i, l)| (i + 1, clean(l)))
        .filter(|(_, l)| !l.is_empty());
    let (_, head) = lines.next().ok_or(BanListError::NotABanList)?;
    let mut nil = parse_header(head, expected)?;
    let mut banned: Vec<String> = Vec::new();
    // At most MAX_BAN_ROWS + 1 names, freed on return.
    let mut seen = std::collections::HashSet::new();
    for (n, line) in lines {
        if line
            .trim_matches(|c: char| c == ',' || c.is_whitespace())
            .eq_ignore_ascii_case("NIL")
        {
            nil = true;
            continue;
        }
        let mut cells = line.split(',').map(clean);
        let number = cells.next().unwrap_or("");
        let symbol = normalise_symbol(cells.next().unwrap_or(""));
        let number: usize = number.parse().map_err(|_| BanListError::BadRow(n))?;
        let symbol_ok = !symbol.is_empty()
            && symbol.len() <= MAX_SYMBOL_BYTES
            && symbol
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'&' | b'-' | b'_' | b'.'));
        if !symbol_ok || cells.any(|c| !c.is_empty()) {
            return Err(BanListError::BadRow(n));
        }
        if number != banned.len() + 1 {
            return Err(BanListError::RowNumberGap(n));
        }
        if banned.len() >= MAX_BAN_ROWS {
            return Err(BanListError::TooManyRows);
        }
        if !seen.insert(symbol.clone()) {
            return Err(BanListError::DuplicateSymbol(symbol));
        }
        banned.push(symbol);
    }
    match (nil, banned.is_empty()) {
        (true, false) => Err(BanListError::NilWithRows),
        (false, true) => Err(BanListError::NoRowsAndNoNil),
        _ => Ok(banned),
    }
}

/// How the day's list stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BanDayState {
    /// A valid list with banned stocks, every name found.
    Listed,
    /// A valid list that says nobody is banned.
    Nil,
    /// No valid list yet, before the morning deadline.
    Waiting,
    /// No list by the morning deadline.
    Missing,
    /// A file arrived and was refused; no valid list is held.
    Bad,
    /// A valid list names a stock today's contract file does not have.
    UnknownNames,
    /// A valid list, but today's contract file is not readable yet.
    NoContracts,
}

impl BanDayState {
    /// Whether "is this stock banned today" has an answer.
    #[must_use]
    pub const fn is_usable(self) -> bool {
        matches!(self, Self::Listed | Self::Nil)
    }
}

/// One banned stock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BannedStock {
    /// The underlying's name as the day's contract file spells it.
    pub symbol: String,
    /// The underlying's own Dhan id and segment code, when the day's mapping
    /// has them (never needed to decide an order).
    pub security_id: Option<u64>,
    pub exchange_segment: Option<u8>,
}

/// One distinct file seen for the day, kept word for word.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BanFileVersion {
    pub source_file: String,
    /// `download` or `local_file`.
    pub origin: String,
    pub first_seen_ist: String,
    pub raw_text: String,
}

/// What was known about the ban list on one day. Written to
/// `data/instrument-cache/` and copied to the cold bucket with the day's
/// other instrument files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BanDayRecord {
    pub schema: u32,
    /// `YYYY-MM-DD`.
    pub trade_date: String,
    pub state: BanDayState,
    /// One plain sentence when the state is not usable.
    pub detail: String,
    /// Whether paper entries were being refused on this list
    /// (`[fno_ban] block_new_entries`).
    pub blocks_entries: bool,
    pub banned: Vec<BannedStock>,
    /// Banned names not found in the day's contract file.
    pub unknown_names: Vec<String>,
    pub updated_ist: String,
    /// Every new valid text of each origin, oldest first; the last one is in
    /// force (a text the other origin also gave sits just before it).
    pub versions: Vec<BanFileVersion>,
}

impl BanDayRecord {
    /// One plain line for the dashboard.
    #[must_use]
    pub fn screen_text(&self) -> String {
        let names = |v: &[String]| v.join(", ");
        let banned: Vec<String> = self.banned.iter().map(|b| b.symbol.clone()).collect();
        let tail = if self.blocks_entries {
            "new practice trades in them are refused"
        } else {
            "shown only, practice trades are not blocked"
        };
        let seen = self
            .versions
            .last()
            .map_or_else(String::new, |v| format!(", file of {}", v.first_seen_ist));
        match self.state {
            BanDayState::Listed => format!(
                "🚫 F&O ban {}: {} stocks ({}){seen}; {tail}",
                self.trade_date,
                banned.len(),
                names(&banned)
            ),
            BanDayState::Nil => format!("F&O ban {}: no stock banned{seen}", self.trade_date),
            BanDayState::UnknownNames => format!(
                "⚠️ F&O ban {}: names not recognised ({}), so no stock counts as clear",
                self.trade_date,
                names(&self.unknown_names)
            ),
            BanDayState::Waiting
            | BanDayState::Missing
            | BanDayState::Bad
            | BanDayState::NoContracts => {
                format!(
                    "⚠️ F&O ban {}: list not usable, {}",
                    self.trade_date, self.detail
                )
            }
        }
    }
}

/// Reads a day record's bytes, refusing one of another day or layout.
#[must_use]
pub fn parse_ban_record(bytes: &[u8], day: NaiveDate) -> Option<BanDayRecord> {
    let r: BanDayRecord = serde_json::from_slice(bytes).ok()?;
    (r.schema == FNO_BAN_RECORD_SCHEMA && r.trade_date == day.format("%Y-%m-%d").to_string())
        .then_some(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 24).expect("date")
    }

    const HEAD: &str = "Securities in Ban For Trade Date 24-DEC-2026:";

    fn file(rows: &[&str]) -> String {
        let mut s = format!("{HEAD}\n");
        for (i, r) in rows.iter().enumerate() {
            s.push_str(&format!("{},{r}\n", i + 1));
        }
        s
    }

    #[test]
    fn test_ban_file_name_and_ban_record_file_name() {
        assert_eq!(ban_file_name(day()), "fo_secban_24122026.csv");
        assert_eq!(ban_record_file_name(day()), "fno-ban-list-2026-12-24.json");
        let d = NaiveDate::from_ymd_opt(2027, 1, 4).expect("date");
        assert_eq!(ban_file_name(d), "fo_secban_04012027.csv");
    }

    #[test]
    fn test_parse_ban_csv_and_normalise_symbol_read_names_exactly() {
        let t = "\u{feff}Securities in Ban For Trade Date 24-Dec-2026: \r\n1, m&m \r\n2,BAJAJ-AUTO\r\n\r\n";
        assert_eq!(
            parse_ban_csv(t, day()),
            Ok(vec!["M&M".to_owned(), "BAJAJ-AUTO".to_owned()])
        );
        assert_eq!(normalise_symbol(" m&m "), "M&M");
    }

    #[test]
    fn test_parse_ban_csv_nil_is_the_only_empty_list() {
        for t in [
            format!("{HEAD} NIL\n"),
            format!("{HEAD}\nNIL\n"),
            format!("{HEAD}\n,NIL,\n"),
        ] {
            assert_eq!(parse_ban_csv(&t, day()), Ok(Vec::new()), "{t:?}");
        }
        // A file cut after line 1 must never read as "no stock banned".
        for t in [HEAD.to_owned(), format!("{HEAD}\r\n")] {
            assert_eq!(parse_ban_csv(&t, day()), Err(BanListError::NoRowsAndNoNil));
        }
    }

    #[test]
    fn test_parse_ban_csv_refuses_every_doubt() {
        let y = "Securities in Ban For Trade Date 23-DEC-2026:\n1,SAIL\n";
        let yesterday = NaiveDate::from_ymd_opt(2026, 12, 23).expect("date");
        let cases: Vec<(String, BanListError)> = vec![
            (String::new(), BanListError::NotABanList),
            (
                "<html><body>Access Denied</body></html>".to_owned(),
                BanListError::NotABanList,
            ),
            (y.to_owned(), BanListError::WrongDate(yesterday)),
            (
                "Securities in Ban For Trade Date :\n1,SAIL\n".to_owned(),
                BanListError::NoTradeDate,
            ),
            (
                "Securities in Ban For Trade Date 31-FEB-2026:\n".to_owned(),
                BanListError::NoTradeDate,
            ),
            (
                format!("{HEAD}\n1,SAIL\n3,GNFC\n"),
                BanListError::RowNumberGap(3),
            ),
            (format!("{HEAD}\n2,SAIL\n"), BanListError::RowNumberGap(2)),
            (format!("{HEAD}\nSAIL\n"), BanListError::BadRow(2)),
            (format!("{HEAD}\n1,\n"), BanListError::BadRow(2)),
            (format!("{HEAD}\n1,SA IL\n"), BanListError::BadRow(2)),
            (format!("{HEAD}\n1,SAIL,X\n"), BanListError::BadRow(2)),
            (
                file(&["SAIL", "sail"]),
                BanListError::DuplicateSymbol("SAIL".to_owned()),
            ),
            (format!("{HEAD} NIL\n1,SAIL\n"), BanListError::NilWithRows),
            (
                "x".repeat(MAX_BAN_FILE_BYTES + 1),
                BanListError::TooLarge(MAX_BAN_FILE_BYTES + 1),
            ),
        ];
        for (text, want) in cases {
            let got = parse_ban_csv(&text, day());
            assert_eq!(got, Err(want.clone()), "{:?}", text.get(..80));
            assert!(!want.to_string().is_empty());
        }
        let many: Vec<String> = (0..=MAX_BAN_ROWS).map(|i| format!("S{i}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert_eq!(
            parse_ban_csv(&file(&many), day()),
            Err(BanListError::TooManyRows)
        );
    }

    fn record(state: BanDayState) -> BanDayRecord {
        BanDayRecord {
            schema: FNO_BAN_RECORD_SCHEMA,
            trade_date: "2026-12-24".to_owned(),
            state,
            detail: "no file yet".to_owned(),
            blocks_entries: false,
            banned: vec![BannedStock {
                symbol: "SAIL".to_owned(),
                security_id: Some(2963),
                exchange_segment: Some(1),
            }],
            unknown_names: vec!["OLDNAME".to_owned()],
            updated_ist: "2026-12-24 08:31:00".to_owned(),
            versions: vec![BanFileVersion {
                source_file: ban_file_name(day()),
                origin: "download".to_owned(),
                first_seen_ist: "2026-12-24 08:31:00".to_owned(),
                raw_text: file(&["SAIL"]),
            }],
        }
    }

    #[test]
    fn test_parse_ban_record_round_trips_and_refuses_another_day() {
        let r = record(BanDayState::Listed);
        let bytes = serde_json::to_vec(&r).expect("json");
        assert_eq!(parse_ban_record(&bytes, day()), Some(r));
        let next = day().succ_opt().expect("next");
        assert_eq!(parse_ban_record(&bytes, next), None);
        assert_eq!(parse_ban_record(b"{", day()), None);
    }

    #[test]
    fn test_screen_text_and_is_usable_never_call_an_unusable_list_clear() {
        assert!(record(BanDayState::Listed).screen_text().contains("SAIL"));
        assert!(
            record(BanDayState::Nil)
                .screen_text()
                .contains("no stock banned")
        );
        for s in [
            BanDayState::Waiting,
            BanDayState::Missing,
            BanDayState::Bad,
            BanDayState::UnknownNames,
            BanDayState::NoContracts,
        ] {
            assert!(!s.is_usable());
            let t = record(s).screen_text();
            assert!(t.contains("⚠️") && !t.contains("no stock banned"), "{t}");
        }
        assert!(BanDayState::Listed.is_usable() && BanDayState::Nil.is_usable());
    }

    proptest! {
        /// Any text at all: never a panic, and an accepted empty list always
        /// comes from a file that says NIL.
        #[test]
        fn proptest_parse_ban_csv_empty_only_with_nil(body in "\\PC{0,200}", with_head in any::<bool>()) {
            let text = if with_head { format!("{HEAD}\n{body}") } else { body };
            if let Ok(v) = parse_ban_csv(&text, day()) {
                prop_assert!(!v.is_empty() || text.to_ascii_uppercase().contains("NIL"));
            }
        }

        /// A valid list cut at any byte is refused, or names only a leading
        /// part of the true list with at most its last name shortened (which
        /// the name check then catches): it is never read as an empty list.
        #[test]
        fn proptest_parse_ban_csv_cut_file_is_never_nobody(
            names in proptest::collection::btree_set("[A-Z][A-Z0-9&-]{1,9}", 1..20),
            cut in 0usize..400,
        ) {
            let names: Vec<&str> = names.iter().map(String::as_str).filter(|n| *n != "NIL").collect();
            prop_assume!(!names.is_empty());
            let full = file(&names);
            prop_assert_eq!(parse_ban_csv(&full, day()).map(|v| v.len()), Ok(names.len()));
            let cut = cut.min(full.len());
            if let Ok(v) = parse_ban_csv(&full[..cut], day()) {
                prop_assert!(!v.is_empty());
                let whole = v.len() - 1;
                for (got, want) in v[..whole].iter().zip(&names) {
                    prop_assert_eq!(got.as_str(), *want);
                }
                prop_assert!(names[whole].starts_with(v[whole].as_str()));
            }
        }
    }

    #[test]
    fn test_every_refused_list_says_why_in_its_own_words() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 24).expect("date");
        let all = [
            BanListError::TooLarge(9),
            BanListError::NotABanList,
            BanListError::NoTradeDate,
            BanListError::WrongDate(day),
            BanListError::NoRowsAndNoNil,
            BanListError::NilWithRows,
            BanListError::BadRow(3),
            BanListError::RowNumberGap(4),
            BanListError::DuplicateSymbol("SAIL".to_owned()),
            BanListError::TooManyRows,
        ];
        let said: std::collections::HashSet<String> = all.iter().map(|e| e.to_string()).collect();
        assert_eq!(said.len(), all.len());
        assert!(said.contains("SAIL is listed twice"));
        assert!(said.contains("the list inside is for 2026-12-24, not today"));
    }
}
