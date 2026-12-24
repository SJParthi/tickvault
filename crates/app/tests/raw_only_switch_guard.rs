//! Owner Quote 68 step 5: neither `market_depth_book` nor `tick_quotes` stops
//! being stored a second time before its rebuild proof is on record, and no
//! new reader of either table appears without a decision about the days that
//! will not be in it.
//!
//! 1. A date in ANY file under `config/`, however TOML spells it, fails the
//!    build unless the dated record under Quote 68 holds [`PROOF_DAYS`] proof
//!    lines for that table, each for a different session day before the date:
//!    the last line of a `tv-raw-rebuild-check` whole-day run, word for word.
//! 2. The setting has no other way in: no script, workflow or deploy file
//!    names it, no code reads settings from the environment, and only
//!    `raw_only_boot.rs` installs a date.
//! 3. Every production file that names either table in code is listed in
//!    [`TABLE_USERS`]. The list is exact in both directions.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use chrono::NaiveDate;
use figment::providers::{Format, Toml};
use tickvault_common::config::{ApplicationConfig, RawOnlyTablesConfig};
use tickvault_common::trading_calendar::TradingCalendar;

const RULE_FILE: &str =
    "docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md";

const BASE_CONFIG: &str = "config/base.toml";

/// The settings' names, for the places that may not carry them.
const SETTING_NAMES: [&str; 3] = [
    "raw_only_tables",
    "market_depth_book_from",
    "tick_quotes_from",
];

/// Places that could rewrite a config or start the app with another one.
const OTHER_WAYS_IN: [&str; 4] = ["deploy", ".github", "scripts", "Makefile"];

/// Whole days that must have come out equal before a table may stop.
const PROOF_DAYS: usize = 5;

/// Every production file whose code names one of the two tables, with what
/// happens to it on a day the table is not stored.
const TABLE_USERS: [(&str, &str); 22] = [
    (
        "crates/api/src/handlers/speed_health.rs",
        "says the rows are kept in the raw recording instead of an empty tile",
    ),
    (
        "crates/app/src/contract_name_repair_boot.rs",
        "names the rows that are stored; a day kept in the recording has fewer",
    ),
    (
        "crates/app/src/coverage_report_boot.rs",
        "asks the day's own record and then never judges a strike silent",
    ),
    (
        "crates/app/src/day_repair/mod.rs",
        "one-off for 2026-11-20, before either table can stop",
    ),
    (
        "crates/app/src/day_repair/rebuild.rs",
        "one-off for 2026-11-20, before either table can stop",
    ),
    (
        "crates/app/src/dhan_feed_stack.rs",
        "creates the tables, which stay: a row the recording cannot prove is stored",
    ),
    (
        "crates/app/src/raw_rebuild/compare.rs",
        "the check itself, whose --raw-only --export-csv gives such a day's rows back",
    ),
    (
        "crates/app/src/restart_holding.rs",
        "asks the day's own record and says that the look-back sees `ticks` only",
    ),
    (
        "crates/app/src/tick_conservation.rs",
        "counts rows kept in the recording apart from rows the database should hold",
    ),
    (
        "crates/storage/src/contract_name_repair.rs",
        "says which tables the repair may rewrite; needs no rows",
    ),
    (
        "crates/storage/src/depth_persistence.rs",
        "the book writer: asks raw_only per batch",
    ),
    (
        "crates/storage/src/depth_stage.rs",
        "writes the rows given to it",
    ),
    (
        "crates/storage/src/held_days.rs",
        "holds whatever partitions exist",
    ),
    (
        "crates/storage/src/ilp_table_gate.rs",
        "gates the writes that remain",
    ),
    (
        "crates/storage/src/partition_archive.rs",
        "archives whatever partitions exist",
    ),
    (
        "crates/storage/src/partition_archive/daily_export.rs",
        "the manifest names a table kept in the recording only from the day's own record",
    ),
    (
        "crates/storage/src/partition_archive/hour_path.rs",
        "archives whatever partitions exist",
    ),
    (
        "crates/storage/src/partition_manager.rs",
        "sweeps whatever partitions exist",
    ),
    ("crates/storage/src/raw_only.rs", "the switch"),
    (
        "crates/storage/src/tick_quotes_persistence.rs",
        "the table's definition",
    ),
    (
        "crates/storage/src/tick_spill_replay.rs",
        "replays rows already spilled, whatever the switch says",
    ),
    (
        "crates/storage/src/tick_stage.rs",
        "writes the rows given to it",
    ),
];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

/// A config file's `[raw_only_tables]`, read by the parser the app uses, so
/// no spelling (a dotted key, an inline table, a comment after the header) is
/// missed. `Err` for a file or a value that does not parse.
fn switches(toml: &str) -> Result<RawOnlyTablesConfig, String> {
    let layer = figment::Figment::new().merge(Toml::string(toml));
    let whole: figment::value::Dict = layer.extract().map_err(|e| e.to_string())?;
    if !whole.contains_key("raw_only_tables") {
        return Ok(RawOnlyTablesConfig::default());
    }
    layer
        .extract_inner("raw_only_tables")
        .map_err(|e| e.to_string())
}

fn calendar() -> TradingCalendar {
    let config: ApplicationConfig = figment::Figment::new()
        .merge(Toml::string(&read(BASE_CONFIG)))
        .extract()
        .expect("the base config");
    TradingCalendar::from_config(&config.trading).expect("the calendar")
}

/// Every file under `rel`, relative to the repository, sorted.
fn files_under(rel: &str) -> Vec<String> {
    let base = root();
    let (mut out, mut waiting) = (Vec::new(), vec![base.join(rel)]);
    while let Some(path) = waiting.pop() {
        if path.is_dir() {
            waiting.extend(
                std::fs::read_dir(&path)
                    .expect("readable folder")
                    .map(|e| e.expect("entry").path()),
            );
        } else if path.is_file() {
            let rel = path.strip_prefix(&base).expect("inside");
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    out.sort();
    out
}

/// The days before `from` the record proves equal for `table`.
fn proven_days(
    calendar: &TradingCalendar,
    record: &str,
    table: &str,
    from: NaiveDate,
) -> BTreeSet<NaiveDate> {
    let start = format!("EQUAL table={table} day=");
    record
        .split(&start)
        .skip(1)
        .filter_map(|rest| {
            let line = rest.lines().next()?;
            let day = NaiveDate::parse_from_str(line.split(' ').next()?, "%Y-%m-%d").ok()?;
            let field = |name: &str| -> Option<u64> {
                line.split(name)
                    .nth(1)?
                    .split(|c: char| !c.is_ascii_digit())
                    .next()?
                    .parse()
                    .ok()
            };
            let (rebuilt, equal) = (field(" rebuilt=")?, field(" equal=")?);
            // A `--hour` run says ` hour=` on this line: it proves one hour.
            let proven = !line.contains(" hour=")
                && rebuilt > 0
                && rebuilt == equal
                && field(" stored=")? == equal
                && field(" differences=")? == 0
                // A weekend's or a holiday's few rows prove nothing.
                && calendar.is_session_day(day)
                && day < from;
            proven.then_some(day)
        })
        .collect()
}

/// What is wrong with one config, against the record.
fn unproven(calendar: &TradingCalendar, toml: &str, record: &str) -> Vec<String> {
    let set = match switches(toml) {
        Ok(set) => set,
        Err(why) => return vec![format!("does not parse: {why}")],
    };
    [
        ("market_depth_book", set.market_depth_book_from),
        ("tick_quotes", set.tick_quotes_from),
    ]
    .into_iter()
    .filter(|(_, from)| !from.is_empty())
    .filter_map(|(table, from)| {
        let Ok(day) = NaiveDate::parse_from_str(&from, "%Y-%m-%d") else {
            return Some(format!("{table} from {from:?}, which is not a date"));
        };
        let days = proven_days(calendar, record, table, day).len();
        (days < PROOF_DAYS)
            .then(|| format!("{table} from {from} with {days} of {PROOF_DAYS} proof days"))
    })
    .collect()
}

#[test]
fn no_table_stops_before_its_proof_is_recorded() {
    let (record, calendar) = (read(RULE_FILE), calendar());
    let configs: Vec<String> = files_under("config")
        .into_iter()
        .filter(|f| f.ends_with(".toml"))
        .collect();
    for known in [BASE_CONFIG, "config/local.toml", "config/production.toml"] {
        assert!(configs.iter().any(|c| c == known), "{known} is not read");
    }
    let base = read(BASE_CONFIG);
    for name in SETTING_NAMES {
        assert!(base.contains(name), "{name} is not in the base config");
    }
    for config in configs {
        assert_eq!(
            unproven(&calendar, &read(&config), &record),
            Vec::<String>::new(),
            "{config}"
        );
    }
}

/// Every way TOML can write the setting is read, and one that cannot be read
/// is never taken for "off".
#[test]
fn every_spelling_of_the_setting_is_seen() {
    let calendar = calendar();
    for toml in [
        "[raw_only_tables]\ntick_quotes_from = \"2027-01-04\"\n",
        "[raw_only_tables] # off\ntick_quotes_from='2027-01-04' # soon\n",
        "[ raw_only_tables ]\n\"tick_quotes_from\" = \"\"\"2027-01-04\"\"\"\n",
        "raw_only_tables.tick_quotes_from = \"2027-01-04\"\n",
        "raw_only_tables = { tick_quotes_from = \"2027-01-04\" }\n",
        "[raw_only_tables]\nmarket_depth_book_from = \"2027-01-04\"\n",
        "[raw_only_tables]\ntick_quotes_from = \"soon\"\n",
        "[raw_only_tables]\ntick_quotes_from = 5\n",
        "raw_only_tables = 5\n",
        "[raw_only_tables\n",
    ] {
        assert_eq!(unproven(&calendar, toml, "").len(), 1, "{toml}");
    }
    for off in ["", "[questdb]\nhost = \"h\"\n", "[raw_only_tables]\n"] {
        assert_eq!(unproven(&calendar, off, ""), Vec::<String>::new(), "{off}");
    }
}

/// Whether code installs a switch, by path or by import.
fn installs(code: &str) -> bool {
    let tight: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    tight.split("raw_only::").skip(1).any(|rest| {
        let group = rest.strip_prefix('{').and_then(|g| g.split('}').next());
        match group {
            Some(names) => names
                .split(',')
                .any(|n| n == "*" || n.starts_with("install")),
            None => rest.starts_with("install") || rest.starts_with('*'),
        }
    })
}

#[test]
fn the_setting_has_no_other_way_in() {
    let mut scanned = 0;
    for place in OTHER_WAYS_IN {
        for file in files_under(place) {
            let Ok(text) = std::fs::read_to_string(root().join(&file)) else {
                continue;
            };
            scanned += 1;
            for name in SETTING_NAMES {
                assert!(!text.contains(name), "{file} names {name}");
            }
        }
    }
    assert!(scanned > 50, "the scan found only {scanned} files");
    let mut installers = BTreeSet::new();
    for file in files_under("crates") {
        if !file.contains("/src/") || !file.ends_with(".rs") || file.ends_with("tests.rs") {
            continue;
        }
        let code = code_of(&read(&file));
        assert!(
            !code.contains("providers::Env") && !code.contains("Env::prefixed("),
            "{file} reads settings from the environment"
        );
        if installs(&code) {
            installers.insert(file);
        }
    }
    let only: BTreeSet<String> = ["crates/app/src/raw_only_boot.rs".to_owned()].into();
    assert_eq!(
        installers, only,
        "only the boot step reads the proven setting"
    );
    for planted in [
        "raw_only::install(t, Some(d));",
        "use tickvault_storage::raw_only::{covers, install as go};",
        "use tickvault_storage::raw_only::*;",
    ] {
        assert!(installs(planted), "{planted}");
    }
    assert!(!installs(
        "use tickvault_storage::raw_only::{RawOnlyTable, covers};"
    ));
}

#[test]
fn the_proof_check_counts_only_whole_equal_days_before_the_date() {
    let toml =
        "[a]\ntick_quotes_from = \"x\"\n[raw_only_tables]\ntick_quotes_from = \"2027-01-04\"\n";
    let line = |day: &str, equal: u32, differences: u32| {
        format!(
            "`EQUAL table=tick_quotes day={day} rebuilt=9 stored=9 equal={equal} differences={differences}`\n"
        )
    };
    let calendar = calendar();
    let unproven = |toml: &str, record: &str| unproven(&calendar, toml, record);
    let days = [
        "2026-12-28",
        "2026-12-29",
        "2026-12-30",
        "2026-12-31",
        "2027-01-01",
    ];
    let mut record: String = days.iter().map(|d| line(d, 9, 0)).collect();
    assert_eq!(unproven(toml, &record), Vec::<String>::new());
    // The same day twice, a later day, a short day, one hour of a day, a
    // weekend day, a day with no date and another table's day never stand in
    // for a missing one.
    record = days[..4].iter().map(|d| line(d, 9, 0)).collect();
    record.push_str(&line("2026-12-28", 9, 0));
    record.push_str(&line("2027-01-04", 9, 0));
    record.push_str(&line("2027-01-01", 8, 0));
    record.push_str(&line("2027-01-01", 9, 1));
    record.push_str(&line("2027-01-01 hour=12", 9, 0));
    record.push_str(&line("2027-01-02", 9, 0));
    record.push_str(&line("2026-12-xx", 9, 0));
    record.push_str(&line("2027-01-01", 9, 0).replace("tick_quotes", "market_depth_book"));
    assert_eq!(unproven(toml, &record).len(), 1);
    assert_eq!(
        unproven("[raw_only_tables]\ntick_quotes_from = \"\"\n", ""),
        Vec::<String>::new()
    );
}

/// A file's code before its test module, without whole-line comments.
fn code_of(source: &str) -> String {
    let end = source.find("#[cfg(test)]\nmod ").unwrap_or(source.len());
    source[..end]
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn names_a_table(code: &str) -> bool {
    [
        "\"tick_quotes\"",
        "\"market_depth_book\"",
        "TICK_QUOTES_TABLE",
        "MARKET_DEPTH_BOOK_TABLE",
        "from tick_quotes",
        "FROM tick_quotes",
        "from market_depth_book",
        "FROM market_depth_book",
        "into tick_quotes",
        "INTO tick_quotes",
        "into market_depth_book",
        "INTO market_depth_book",
    ]
    .iter()
    .any(|t| code.contains(t))
}

#[test]
fn every_user_of_either_table_is_listed_with_its_answer() {
    let base = root();
    let mut found = BTreeSet::new();
    let mut scanned = 0;
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(base.join("crates"))
        .expect("crates")
        .map(|e| e.expect("entry").path().join("src"))
        .filter(|p| p.is_dir())
        .collect();
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).expect("readable folder") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let rel = path
                .strip_prefix(&base)
                .expect("inside")
                .to_string_lossy()
                .replace('\\', "/");
            if !rel.ends_with(".rs") || rel.ends_with("tests.rs") {
                continue;
            }
            scanned += 1;
            if names_a_table(&code_of(&read(&rel))) {
                found.insert(rel);
            }
        }
    }
    assert!(scanned > 200, "the scan found only {scanned} files");
    let listed: BTreeSet<String> = TABLE_USERS.iter().map(|(f, _)| (*f).to_owned()).collect();
    assert_eq!(
        found, listed,
        "a file names market_depth_book or tick_quotes and has no answer in TABLE_USERS for a \
         day those rows are kept in the raw recording only (or a listed file no longer does)"
    );
    assert!(TABLE_USERS.iter().all(|(_, why)| why.len() > 9));
}
