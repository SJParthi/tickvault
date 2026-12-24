//! Tests of [`super`].

use super::*;
use crate::contract_facts::tests::{calendar, day, option};
use tickvault_trading::brutex_host::Refusal;
use tickvault_trading::brutex_host::engine::{BarInput, IntentSink, TickInput};
use tickvault_trading::brutex_host::recipe::{ParamSnapshot, Recipe};

const FNO: u8 = 2;

fn key(security_id: u64, exchange_segment: u8) -> InstrumentKey {
    InstrumentKey {
        security_id,
        exchange_segment,
    }
}

fn spec(lot_size: u32) -> ContractSpec {
    ContractSpec {
        tick_paise: 5,
        lot_size,
        symbol: "TEST".to_owned(),
    }
}

fn table() -> ContractFactsDay {
    let mut no_lot = option(4, "OPTIDX", "NIFTY", 20_261_229, 2_600_000, "PE");
    no_lot.z = 0;
    let mut twin = option(5, "OPTIDX", "NIFTY", 20_261_229, 2_600_000, "PE");
    let first_twin = twin.clone();
    twin.s += 5_000;
    build_contract_facts(
        &[
            option(1, "OPTIDX", "NIFTY", 20_261_229, 2_600_000, "CE"),
            option(3, "OPTIDX", "NIFTY", 20_261_222, 2_600_000, "CE"),
            no_lot,
            first_twin,
            twin,
        ],
        day(2026, 12, 24),
        &calendar(),
        &[],
    )
}

#[test]
fn test_sheet_rows_gives_every_contract_and_skips_spot() {
    let universe = [key(13, 0), key(1, FNO), key(2_885, 1)];
    let specs = HashMap::from([(key(1, FNO), spec(65)), (key(2_885, 1), spec(1))]);
    let rows = sheet_rows(&universe, &specs, &table()).expect("all known");
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].key, rows[0].lot_size), (key(1, FNO), 65));
}

/// Every contract that does not match is named, not only the first.
#[test]
fn test_sheet_rows_names_every_problem() {
    let universe: Vec<InstrumentKey> = [1, 3, 4, 5, 9].map(|id| key(id, FNO)).to_vec();
    // Yesterday's lot in the setup.
    let specs = HashMap::from([(key(1, FNO), spec(75))]);
    let problems = sheet_rows(&universe, &specs, &table()).expect_err("refused");
    assert_eq!(problems.len(), 5, "{problems:?}");
    for (p, want) in problems.iter().zip([
        "lot 75, the file 65",
        "expired",
        "no lot",
        "share the id",
        "not in today's file",
    ]) {
        assert!(p.contains(want), "{p} should say {want}");
    }
}

/// Records the sheet it was given; refuses it on demand. TEST DOUBLE.
#[derive(Default)]
struct Reads {
    rows: Option<usize>,
    refuse: bool,
}

impl StrategyEngine for Reads {
    fn load_contracts(&mut self, sheet: &[ContractFacts]) -> Result<(), Refusal> {
        self.rows = Some(sheet.len());
        if self.refuse {
            return Err(Refusal::Engine("needs a weekly".to_owned()));
        }
        Ok(())
    }
    fn configure(
        &mut self,
        _recipe: &Recipe,
        _params: Option<&ParamSnapshot>,
        _universe: &[InstrumentKey],
    ) -> Result<(), Refusal> {
        Ok(())
    }
    fn on_tick(&mut self, _tick: &TickInput, _out: &mut IntentSink) {}
    fn on_bar(&mut self, _bar: &BarInput, _out: &mut IntentSink) {}
    fn value_columns(&self) -> &[String] {
        &[]
    }
    fn bar_values(&self, _key: InstrumentKey, _timeframe: u8, _out: &mut [f64]) -> bool {
        false
    }
}

fn setup(universe: Vec<InstrumentKey>) -> ChainSetup {
    let mut s = crate::live_fill::test_support::setup();
    s.universe = universe;
    s.contracts.clear();
    // 1999-01-04: no contract file of that day exists.
    s.trading_day = 10_595;
    s
}

fn shipped_config() -> ApplicationConfig {
    use figment::Figment;
    use figment::providers::{Format, Toml};
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
    Figment::new()
        .merge(Toml::file(path))
        .extract()
        .expect("config/base.toml must parse")
}

/// Shares and indices need no file; a contract with no file refuses the
/// start and never reaches the engine; an engine's own refusal is passed on.
#[test]
fn test_hand_over_contract_sheet_needs_the_file_only_for_contracts() {
    let config = shipped_config();
    let mut e = Reads::default();
    let spot = setup(vec![key(13, 0), key(2_885, 1)]);
    hand_over_contract_sheet(&mut e, &spot, &config).expect("no contracts");
    assert_eq!(e.rows, Some(0));
    let mut e = Reads::default();
    let contracts = setup(vec![key(1, FNO)]);
    assert!(hand_over_contract_sheet(&mut e, &contracts, &config).is_err());
    assert_eq!(e.rows, None);
    let mut e = Reads {
        refuse: true,
        ..Reads::default()
    };
    let err = hand_over_contract_sheet(&mut e, &spot, &config).expect_err("refused");
    assert!(err.to_string().contains("needs a weekly"), "{err}");
}

#[test]
fn test_checked_sheet_refusal_names_the_contracts() {
    let err = checked_sheet(&setup(vec![key(9, FNO)]), &table()).expect_err("refused");
    assert!(
        err.to_string().contains("2/9: not in today's file"),
        "{err}"
    );
}

/// A missing file is "missing", never an empty table.
#[test]
fn test_look_says_missing_for_a_day_with_no_file() {
    assert!(matches!(
        look(day(1999, 1, 4), None, &calendar()),
        Look::Missing
    ));
}

/// Yesterday's labels never name today's contracts.
#[test]
fn test_labels_are_stale_on_another_day_only() {
    let today = day(2026, 12, 24);
    assert!(!labels_are_stale(None, today));
    assert!(!labels_are_stale(Some(today), today));
    assert!(labels_are_stale(Some(day(2026, 12, 23)), today));
}

/// The labels go by their own day, whether or not this task ever read the
/// contract file of that day; today's stay.
#[test]
fn test_drop_stale_labels_judges_the_day_the_labels_carry() {
    let index = crate::leg_identity::new_shared_leg_identity_index();
    let labels = |d| Some(Arc::new((d, HashMap::new())));
    index.store(labels(day(2026, 12, 23)));
    drop_stale_labels(&index, day(2026, 12, 23));
    assert!(index.load().is_some(), "today's labels stay");
    drop_stale_labels(&index, day(2026, 12, 24));
    assert!(index.load().is_none(), "yesterday's labels are gone");
    drop_stale_labels(&index, day(2026, 12, 24));
    assert!(index.load().is_none(), "nothing to drop is fine");
}

/// A damaged newest file is passed over for the one before it, so the check
/// that names moved expiry dates still has something to compare with.
#[test]
fn test_newest_readable_passes_over_a_damaged_file() {
    let good = |id| {
        let rows = [option(id, "OPTIDX", "NIFTY", 20_261_229, 2_600_000, "CE")];
        serde_json::to_vec(&rows).expect("rows")
    };
    let today = day(2026, 12, 24);
    let read = |d: NaiveDate| match chrono::Datelike::day(&d) {
        23 => Some(b"[{ half a file".to_vec()),
        22 => Some(good(22)),
        21 => Some(good(21)),
        _ => None,
    };
    let rows = newest_readable(today, read).expect("the file of the 22nd");
    assert_eq!((rows.len(), rows[0].i), (1, 22));
    // Today's own file is never "earlier", and the search is bounded.
    let far = |d: NaiveDate| (d >= today || d < day(2026, 12, 17)).then(|| good(1));
    assert!(newest_readable(today, far).is_none());
}

/// The real files: the newest one before today, never today's own, and none
/// further back than the week that is kept.
#[test]
fn test_earlier_file_reads_the_newest_file_before_today() {
    // No other test uses these dates or the week around them.
    let write = |d: NaiveDate, id| {
        let path = contract_artifact_path(&iso(d));
        std::fs::create_dir_all(path.parent().expect("folder")).expect("folder");
        let rows = [option(id, "OPTIDX", "NIFTY", 20_980_527, 2_600_000, "CE")];
        std::fs::write(&path, serde_json::to_vec(&rows).expect("rows")).expect("write");
        path
    };
    let paths = [
        write(day(2098, 5, 12), 12),
        write(day(2098, 5, 14), 14),
        write(day(2098, 5, 15), 15),
    ];
    let ids = |today| earlier_file(today).map(|rows| rows.iter().map(|r| r.i).collect::<Vec<_>>());
    let got = [
        ids(day(2098, 5, 15)),
        ids(day(2098, 5, 14)),
        ids(day(2098, 5, 12)),
        ids(day(2098, 5, 22)),
        ids(day(2098, 5, 23)),
    ];
    for p in paths {
        let _ = std::fs::remove_file(p);
    }
    assert_eq!(
        got,
        [Some(vec![14]), Some(vec![12]), None, Some(vec![15]), None]
    );
}

#[test]
fn test_secs_until_lot_check_and_next_day() {
    assert_eq!(secs_until_lot_check(16 * 3_600), 300);
    assert_eq!(secs_until_lot_check(LOT_CHECK_SECS_OF_DAY_IST), 0);
    assert_eq!(secs_until_lot_check(23 * 3_600), 0);
    assert_eq!(secs_until_next_day(86_399), 6);
    assert_eq!(secs_until_next_day(0), 86_405);
}
