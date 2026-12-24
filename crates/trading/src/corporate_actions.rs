//! Reads a dated list of corporate actions: which share has a split, bonus,
//! rights issue, demerger, merger or dividend, and on which day.
//!
//! The file is brutex's own reference table `corporate_actions` (its
//! `brutex-reference 1` text format), so one list serves both and no second
//! format exists. tickvault only reads it. Nobody downloads it: whether NSE's
//! own page answers an unattended program is not proven.
//!
//! ```text
//! brutex-reference 1
//! table corporate_actions
//! generation 3
//! source <where it was read>
//! source_sha256 <64 hex, or ->
//! fetched 2026-12-23
//! status sourced
//! decision D-7195
//! columns symbol|isin|ex_date|kind|num|den|tag|after|evidence
//! row SAIL|INE114A01011|2026-12-24|split|5|1|nse|-|<circular>
//! rows 1
//! sha256 <64 hex of every byte before this line>
//! ```
//!
//! # The rule carried over from brutex
//!
//! A row tagged `nse` in a `sourced` file knows its kind. A row tagged
//! `measured` was read off prices: it may mark a day and never says what
//! happened, so its kind must be `unclassed`. A file that breaks this, fails
//! its checksum or its row count is refused whole; nothing falls back.
//!
//! # Where this differs from brutex
//!
//! It keeps only what a day check needs and answers no price factor: no past
//! price is adjusted here. Rows need not ascend by symbol. Reading is O(rows),
//! once per file, off the price path.

// O(1) EXEMPT: begin — cold path: one small file, read when it changes.

use chrono::NaiveDate;
use sha2::{Digest, Sha256};

/// A longer file is refused.
pub const MAX_ACTION_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// More rows are refused.
const MAX_ACTION_ROWS: usize = 200_000;
/// brutex's column list for this table.
const COLUMNS: &str = "symbol|isin|ex_date|kind|num|den|tag|after|evidence";

/// What happened to the share.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActionKind {
    Split,
    Bonus,
    Rights,
    Demerger,
    Merger,
    Dividend,
    /// Measured from prices: the data cannot say which.
    Unclassed,
}

impl ActionKind {
    fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "split" => Self::Split,
            "bonus" => Self::Bonus,
            "rights" => Self::Rights,
            "demerger" => Self::Demerger,
            "merger" => Self::Merger,
            "dividend" => Self::Dividend,
            "unclassed" => Self::Unclassed,
            _ => return None,
        })
    }

    /// The file's own word.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Split => "split",
            Self::Bonus => "bonus",
            Self::Rights => "rights",
            Self::Demerger => "demerger",
            Self::Merger => "merger",
            Self::Dividend => "dividend",
            Self::Unclassed => "unclassed",
        }
    }
}

/// One row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorporateAction {
    pub symbol: String,
    pub isin: Option<String>,
    /// On a day with no session it applies at the next session.
    pub ex_date: NaiveDate,
    pub kind: ActionKind,
    /// One old share becomes `num / den` new ones.
    pub num: u64,
    pub den: u64,
    /// For a measured row, the last day seen on the old basis.
    pub after: Option<NaiveDate>,
}

/// A whole list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionList {
    /// The day its source was read: an event announced later is not in it.
    pub fetched: NaiveDate,
    pub rows: Vec<CorporateAction>,
}

fn day(text: &str) -> Option<NaiveDate> {
    // chrono alone would take `2026-1-5`.
    (text.len() == 10)
        .then(|| NaiveDate::parse_from_str(text, "%Y-%m-%d").ok())
        .flatten()
}

fn hex_of(bytes: &[u8]) -> String {
    crate::brutex_host::hex_lower(&Sha256::digest(bytes))
}

/// The value of the next line, which must be `<name> <value>`.
fn header<'a>(lines: &mut std::str::Lines<'a>, name: &str) -> Result<&'a str, String> {
    lines
        .next()
        .and_then(|l| l.strip_prefix(name))
        .and_then(|l| l.strip_prefix(' '))
        .ok_or_else(|| format!("the `{name}` line is missing"))
}

/// Checks and reads a list.
///
/// # Errors
///
/// Says what is wrong with the file; nothing of a refused file is used.
pub fn parse_action_list(bytes: &[u8]) -> Result<ActionList, String> {
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_ACTION_FILE_BYTES {
        return Err("the file is too long".to_owned());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "the file is not text".to_owned())?;
    // The checksum first: bytes that are not the bytes written say nothing.
    let body_end = text
        .trim_end_matches('\n')
        .rfind('\n')
        .map_or(0, |at| at + 1);
    let (body, last) = text.split_at(body_end);
    let claimed = last
        .strip_prefix("sha256 ")
        .and_then(|r| r.strip_suffix('\n'))
        .ok_or("the last line is not `sha256 <hex>`: the file is cut short")?;
    if claimed != hex_of(body.as_bytes()) {
        return Err("the checksum does not match the file".to_owned());
    }
    let mut lines = body.lines();
    if header(&mut lines, "brutex-reference")? != "1" {
        return Err("another version of the format".to_owned());
    }
    if header(&mut lines, "table")? != "corporate_actions" {
        return Err("another table".to_owned());
    }
    for name in ["generation", "source", "source_sha256"] {
        header(&mut lines, name)?;
    }
    let fetched = day(header(&mut lines, "fetched")?).ok_or("the `fetched` day is not a date")?;
    let sourced = match header(&mut lines, "status")? {
        "sourced" => true,
        "measured" => false,
        _ => return Err("the `status` is neither sourced nor measured".to_owned()),
    };
    header(&mut lines, "decision")?;
    if header(&mut lines, "columns")? != COLUMNS {
        return Err("other columns than expected".to_owned());
    }
    let mut rows = Vec::new();
    let mut count = None;
    for line in lines {
        if count.is_some() {
            return Err("a line after the row count".to_owned());
        }
        if let Some(fields) = line.strip_prefix("row ") {
            if rows.len() >= MAX_ACTION_ROWS {
                return Err("too many rows".to_owned());
            }
            let row = action(fields, sourced)
                .ok_or_else(|| format!("row {} cannot be read", rows.len() + 1))?;
            rows.push(row);
        } else if let Some(n) = line.strip_prefix("rows ") {
            count = n.parse::<usize>().ok();
            if count.is_none() {
                return Err("the row count is not a number".to_owned());
            }
        } else {
            return Err("a line that is neither a row nor the row count".to_owned());
        }
    }
    if count != Some(rows.len()) {
        return Err("the row count does not match the rows".to_owned());
    }
    Ok(ActionList { fetched, rows })
}

/// One row, or `None` for anything out of the rule in the module docs.
fn action(fields: &str, sourced: bool) -> Option<CorporateAction> {
    let f: Vec<&str> = fields.split('|').collect();
    let [symbol, isin, ex_date, kind, num, den, tag, after, evidence] = f.as_slice() else {
        return None;
    };
    if symbol.trim().is_empty() || symbol.trim() != *symbol || evidence.is_empty() {
        return None;
    }
    let isin = match *isin {
        "-" => None,
        i if i.len() == 12
            && i.bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()) =>
        {
            Some(i.to_owned())
        }
        _ => return None,
    };
    let kind = ActionKind::parse(kind)?;
    // An `nse` row knows its kind, in a sourced file only; a measured one
    // never does.
    let lawful = match *tag {
        "nse" => sourced && kind != ActionKind::Unclassed,
        "measured" => kind == ActionKind::Unclassed,
        _ => false,
    };
    let (num, den) = (num.parse::<u64>().ok()?, den.parse::<u64>().ok()?);
    if !lawful || num == 0 || den == 0 {
        return None;
    }
    let after = match *after {
        "-" => None,
        d => Some(day(d)?),
    };
    Some(CorporateAction {
        symbol: (*symbol).to_owned(),
        isin,
        ex_date: day(ex_date)?,
        kind,
        num,
        den,
        after,
    })
}

// O(1) EXEMPT: end

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn file(status: &str, rows: &[&str]) -> String {
        let mut t = format!(
            "brutex-reference 1\ntable corporate_actions\ngeneration 3\nsource test\n\
             source_sha256 -\nfetched 2026-12-23\nstatus {status}\ndecision D-1\n\
             columns {COLUMNS}\n"
        );
        for r in rows {
            t.push_str(&format!("row {r}\n"));
        }
        t.push_str(&format!("rows {}\n", rows.len()));
        let sum = hex_of(t.as_bytes());
        t.push_str(&format!("sha256 {sum}\n"));
        t
    }

    const SPLIT: &str = "SAIL|INE114A01011|2026-12-24|split|5|1|nse|-|circular 1";
    const STEP: &str = "NTPC|-|2026-12-24|unclassed|2|1|measured|2026-12-23|runs 4 to 5";

    #[test]
    fn test_parse_action_list_reads_a_sourced_and_a_measured_row() {
        let l = parse_action_list(file("sourced", &[SPLIT, STEP]).as_bytes()).expect("list");
        assert_eq!(l.fetched, day("2026-12-23").expect("day"));
        assert_eq!(l.rows.len(), 2);
        assert_eq!(l.rows[0].kind, ActionKind::Split);
        assert_eq!((l.rows[0].num, l.rows[0].den), (5, 1));
        assert_eq!(l.rows[0].isin.as_deref(), Some("INE114A01011"));
        assert_eq!(l.rows[1].kind, ActionKind::Unclassed);
        assert_eq!(l.rows[1].after, day("2026-12-23"));
        // No rows is a list that says "nothing", not a refusal.
        assert!(
            parse_action_list(file("sourced", &[]).as_bytes())
                .expect("empty")
                .rows
                .is_empty()
        );
    }

    #[test]
    fn test_parse_action_list_refuses_damage_and_unlawful_rows() {
        let good = file("sourced", &[SPLIT]);
        // One changed byte, a cut file, a missing checksum.
        assert!(parse_action_list(good.replace("|5|1|", "|4|1|").as_bytes()).is_err());
        assert!(parse_action_list(&good.as_bytes()[..good.len() - 1]).is_err());
        assert!(parse_action_list(&good.as_bytes()[..good.len() / 2]).is_err());
        assert!(parse_action_list(b"").is_err());
        assert!(parse_action_list(&[0xff, 0xfe]).is_err());
        // An exchange row in a file that is not sourced; a measured row that
        // names a kind; an exchange row that names none.
        assert!(parse_action_list(file("measured", &[SPLIT]).as_bytes()).is_err());
        for bad in [
            "NTPC|-|2026-12-24|split|2|1|measured|-|x",
            "NTPC|-|2026-12-24|unclassed|2|1|nse|-|x",
            "NTPC|-|2026-12-24|buyback|2|1|nse|-|x",
            "NTPC|-|2026-12-24|split|0|1|nse|-|x",
            "NTPC|-|2026-12-24|split|2|0|nse|-|x",
            "NTPC|-|2026-13-24|split|2|1|nse|-|x",
            "NTPC|-|2026-1-24|split|2|1|nse|-|x",
            "NTPC|SHORT|2026-12-24|split|2|1|nse|-|x",
            " NTPC|-|2026-12-24|split|2|1|nse|-|x",
            "NTPC|-|2026-12-24|split|2|1|nse|-",
        ] {
            assert!(
                parse_action_list(file("sourced", &[bad]).as_bytes()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn test_as_str_reads_back_as_the_same_kind() {
        for k in [
            ActionKind::Split,
            ActionKind::Bonus,
            ActionKind::Rights,
            ActionKind::Demerger,
            ActionKind::Merger,
            ActionKind::Dividend,
            ActionKind::Unclassed,
        ] {
            assert_eq!(ActionKind::parse(k.as_str()), Some(k));
        }
    }

    proptest! {
        /// Whatever the bytes, the reader answers and never panics.
        #[test]
        fn proptest_parse_action_list_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..400)) {
            let _ = parse_action_list(&bytes);
        }

        /// Any one byte changed anywhere is refused.
        #[test]
        fn proptest_parse_action_list_refuses_any_changed_byte(at in 0usize..10_000, add in 1u8..255) {
            let mut bytes = file("sourced", &[SPLIT, STEP]).into_bytes();
            let at = at % bytes.len();
            bytes[at] = bytes[at].wrapping_add(add);
            prop_assert!(parse_action_list(&bytes).is_err());
        }
    }
}
