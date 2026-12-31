use super::super::OvernightRefusal;
use super::super::tests::DAY_START;
use super::*;
use proptest::prelude::*;

const FNO: ExchangeSegment = ExchangeSegment::NseFno;
const EQ: ExchangeSegment = ExchangeSegment::NseEquity;

/// Thursday.
fn today() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 24).expect("date")
}

fn back(days: i64) -> NaiveDate {
    today() - TimeDelta::days(days)
}

fn at(h: u32, m: u32) -> NaiveDateTime {
    today().and_hms_opt(h, m, 0).expect("time")
}

fn weekday(d: NaiveDate) -> bool {
    d.weekday().number_from_monday() <= 5
}

/// 08:31 IST.
const MORNING: u32 = 30_660;
/// 20:00 IST.
const EVENING: u32 = 72_000;

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("tv-overnight-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        Self(dir)
    }

    /// Writes a file the way the instrument build does (a rename over the old
    /// one), last changed at `secs` of the IST day `date`.
    fn put(path: &Path, body: &[u8], date: NaiveDate, secs: u32) {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, body).expect("write");
        std::fs::File::options()
            .write(true)
            .open(&tmp)
            .expect("open")
            .set_modified(ist_instant(date, secs))
            .expect("file time");
        std::fs::rename(&tmp, path).expect("rename");
    }

    /// `(name, first id, lowest strike paise, step, lot)`, 20 calls each,
    /// written at 08:31 of that day.
    fn contracts(&self, date: NaiveDate, stocks: &[(&str, u64, i64, i64, u32)]) {
        self.contracts_at(date, MORNING, stocks);
    }

    fn contracts_at(&self, date: NaiveDate, secs: u32, stocks: &[(&str, u64, i64, i64, u32)]) {
        let rows: Vec<ContractRow> = stocks
            .iter()
            .flat_map(|&(name, id, low, step, lot)| {
                (0_i64..20).zip(id..).map(move |(k, id)| ContractRow {
                    i: id,
                    x: "NSE".to_owned(),
                    c: "OPTSTK".to_owned(),
                    e: 20_261_229,
                    s: low + k * step,
                    l: "CE".to_owned(),
                    u: name.to_owned(),
                    z: lot,
                })
            })
            .collect();
        let json = serde_json::to_vec(&rows).expect("json");
        Self::put(&contracts_path(&self.0, date), &json, date, secs);
    }

    fn shares(&self, date: NaiveDate, shares: &[(u64, &str, &str)]) {
        let m: Vec<serde_json::Value> = shares
            .iter()
            .map(|(id, s, i)| {
                serde_json::json!({"index_name": "FNO_UNDERLYING", "symbol": s, "isin": i,
                    "security_id": id, "exchange_segment": 1})
            })
            .collect();
        let json = serde_json::json!({"count": m.len(), "mappings": m}).to_string();
        for p in share_paths(&self.0, date) {
            Self::put(&p, json.as_bytes(), date, MORNING);
        }
    }

    fn evaluate(&self, prices: &Prices) -> (OvernightRecord, Option<OvernightTable>) {
        evaluate(&Inputs {
            dir: &self.0,
            kept: &self.0,
            date: today(),
            is_session: &weekday,
            cfg: &OvernightCheckConfig::default(),
            prices,
            now: at(8, 40),
        })
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const SHARES: [(u64, &str, &str); 2] =
    [(102, "SAIL", "INE114A01011"), (103, "NTPC", "INE733E01010")];
const SAIL: (&str, u64, i64, i64, u32) = ("SAIL", 200, 100_000, 1_000, 1_000);
const SAIL_FIVE: (&str, u64, i64, i64, u32) = ("SAIL", 200, 20_000, 200, 5_000);
const NTPC: (&str, u64, i64, i64, u32) = ("NTPC", 300, 30_000, 500, 1_500);

fn line(id: u64, ours: f64, close: f64, open: f64) -> PriceLine {
    PriceLine {
        id,
        ours: Some(ours),
        close: Some(close),
        open: Some(open),
    }
}

fn kinds(r: &OvernightRecord, name: &str) -> Vec<ChangeKind> {
    r.names
        .iter()
        .find(|n| n.symbol == name)
        .map(|n| n.changes.iter().map(|c| c.kind).collect())
        .unwrap_or_default()
}

/// Yesterday and today with SAIL split 1 into 5.
fn split_day(tag: &str) -> Dir {
    let d = Dir::new(tag);
    d.contracts(back(1), &[SAIL, NTPC]);
    d.contracts(today(), &[SAIL_FIVE, NTPC]);
    d.shares(back(1), &SHARES);
    d.shares(today(), &SHARES);
    d
}

#[test]
fn test_evaluate_a_split_is_named_and_the_quiet_name_is_not() {
    let d = split_day("split");
    let (r, table) = d.evaluate(&Prices::Pending);
    assert_eq!(r.state, OvernightState::Changed);
    assert_eq!(r.compared_with.as_deref(), Some("2026-12-23"));
    assert_eq!(kinds(&r, "SAIL"), [ChangeKind::SplitLike]);
    assert_eq!(r.names.len(), 1);
    assert_eq!(r.not_comparable, [(102, 1)]);
    assert!(!r.market_wide);
    assert_eq!(r.ex_date_list, SideState::Missing);
    let g = super::super::default_gate();
    g.set_blocking(true);
    g.publish(Arc::new(table.expect("table")));
    let t = DAY_START + 34_000;
    assert_eq!(g.refuses(t, 200, FNO), Some(OvernightRefusal::Changed));
    assert_eq!(g.refuses(t, 102, EQ), Some(OvernightRefusal::Changed));
    assert_eq!(g.refuses(t, 300, FNO), None);
    assert_eq!(g.refuses(t, 103, EQ), None);
}

#[test]
fn test_evaluate_a_cleared_name_trades_again_and_stays_on_the_record() {
    let d = split_day("cleared");
    std::fs::write(
        cleared_path(&d.0, today()),
        "# looked at the circular\n sail  # 1 into 5\n",
    )
    .expect("write");
    let (r, table) = d.evaluate(&Prices::Pending);
    assert!(r.names[0].cleared);
    let g = super::super::default_gate();
    g.set_blocking(true);
    g.publish(Arc::new(table.expect("table")));
    assert_eq!(g.refuses(DAY_START + 1, 200, FNO), None);
}

/// The broker's price says whether its change % can be believed.
#[test]
fn test_evaluate_prices_decide_what_may_be_shown() {
    let d = split_day("prices");
    // The broker still sends the old close: the 80% fall is not one, and the
    // split explains it.
    let (r, _) = d.evaluate(&Prices::Ready(vec![
        line(102, 1_000.0, 1_000.0, 200.0),
        line(103, 300.0, 300.5, 301.0),
    ]));
    assert_eq!(kinds(&r, "SAIL"), [ChangeKind::SplitLike]);
    assert_eq!(r.not_comparable, [(102, 1)]);
    // The broker rescaled it: the change is true and is shown.
    let (r, _) = d.evaluate(&Prices::Ready(vec![line(102, 1_000.0, 200.0, 203.0)]));
    assert_eq!(
        kinds(&r, "SAIL"),
        [ChangeKind::SplitLike, ChangeKind::PriceBasis]
    );
    assert!(r.not_comparable.is_empty());
    // NTPC falls 30% with nothing to explain it: flagged, and still shown.
    let (r, _) = d.evaluate(&Prices::Ready(vec![line(103, 300.0, 300.0, 210.0)]));
    assert_eq!(kinds(&r, "NTPC"), [ChangeKind::PriceJump]);
    assert_eq!(r.not_comparable, [(102, 1)]);
    // A missing or absurd price judges nothing and is counted.
    let bad = PriceLine {
        id: 103,
        ours: None,
        close: Some(300.0),
        open: Some(f64::NAN),
    };
    let (r, _) = d.evaluate(&Prices::Ready(vec![bad, line(103, 0.0, 300.0, 300.0)]));
    assert_eq!(r.prices_unknown, 2);
    assert!(kinds(&r, "NTPC").is_empty());
}

#[test]
fn test_evaluate_without_an_earlier_session_nothing_is_called_clean() {
    let d = Dir::new("nobase");
    d.contracts(today(), &[SAIL]);
    d.shares(today(), &SHARES);
    let (r, table) = d.evaluate(&Prices::Off);
    assert_eq!(r.state, OvernightState::NotCompared);
    assert_eq!(r.compared_with, None);
    assert_eq!(r.price_check, SideState::Off);
    let g = super::super::default_gate();
    g.set_blocking(true);
    g.publish(Arc::new(table.expect("table")));
    assert_eq!(
        g.refuses(DAY_START + 1, 200, FNO),
        Some(OvernightRefusal::Unchecked)
    );
    // A cut file of the last session is no comparison either.
    d.contracts(back(1), &[]);
    let (r, _) = d.evaluate(&Prices::Off);
    assert_eq!(r.state, OvernightState::NotCompared);
    assert!(r.detail.contains("no usable contracts"), "{}", r.detail);
    // No file of today at all: waiting, and no table to answer from.
    std::fs::remove_file(contracts_path(&d.0, today())).expect("remove");
    let (r, table) = d.evaluate(&Prices::Off);
    assert_eq!(r.state, OvernightState::Waiting);
    assert!(table.is_none());
}

/// A file of today that was filled from yesterday is never called unchanged,
/// and the note stops counting once a file of another length replaces it.
#[test]
fn test_evaluate_a_filled_contract_file_is_not_compared() {
    let d = Dir::new("filled");
    d.contracts(back(1), &[SAIL, NTPC]);
    d.contracts(today(), &[SAIL, NTPC]);
    d.shares(back(1), &SHARES);
    d.shares(today(), &SHARES);
    let (r, _) = d.evaluate(&Prices::Off);
    assert_eq!(r.state, OvernightState::Clean, "{}", r.detail);
    let len = stamp(&contracts_path(&d.0, today())).expect("file").0;
    let note = serde_json::json!({"bytes": len, "from_day": "2026-12-23",
        "why": "cut", "received": 1, "added": 39});
    std::fs::write(
        d.0.join("dhan-completed-contracts-2026-12-24.json"),
        note.to_string(),
    )
    .expect("note");
    let (r, _) = d.evaluate(&Prices::Off);
    assert_eq!(r.state, OvernightState::NotCompared);
    assert!(r.detail.contains("filled from 2026-12-23"), "{}", r.detail);
    d.contracts(today(), &[SAIL]);
    let (r, _) = d.evaluate(&Prices::Off);
    assert!(!r.detail.contains("filled from"), "{}", r.detail);
}

/// A build after the close writes over the contract file and its note. The
/// kept morning file still has its own note, so it is still not compared.
#[test]
fn test_regression_completed_note_path_is_kept_with_the_morning_file() {
    let d = Dir::new("filled-kept");
    let kept = d.0.join(KEPT_DIR);
    let note_of = |secs: u32, why: &str| {
        let len = stamp(&contracts_path(&d.0, today())).expect("file").0;
        let note = serde_json::json!({"bytes": len, "from_day": "2026-12-23",
            "why": why, "received": 1, "added": 39})
        .to_string();
        let path = crate::dhan_universe::completed_note_path(&d.0, &text(today()));
        Dir::put(&path, note.as_bytes(), today(), secs);
    };
    d.contracts(back(1), &[SAIL, NTPC]);
    d.contracts(today(), &[SAIL, NTPC]);
    d.shares(back(1), &SHARES);
    d.shares(today(), &SHARES);
    note_of(MORNING, "cut");
    let look = || {
        keep_morning_files(&d.0, &kept, &[today(), back(1)]).expect("keep");
        let (r, _) = evaluate(&Inputs {
            dir: &d.0,
            kept: &kept,
            date: today(),
            is_session: &weekday,
            cfg: &OvernightCheckConfig::default(),
            prices: &Prices::Off,
            now: at(8, 40),
        });
        assert_eq!(r.state, OvernightState::NotCompared, "{}", r.detail);
        assert!(r.detail.contains("(cut)"), "{}", r.detail);
    };
    look();
    d.contracts_at(today(), EVENING, &[SAIL]);
    note_of(EVENING, "cut again");
    look();
    // Past the look back the kept note goes too.
    keep_morning_files(&d.0, &kept, &[back(-8)]).expect("keep");
    assert!(!crate::dhan_universe::completed_note_path(&kept, &text(today())).exists());
}

/// A missing last session is bridged and said; a damaged one too.
#[test]
fn test_evaluate_falls_back_to_an_older_session_and_says_so() {
    let d = Dir::new("older");
    d.contracts(back(2), &[SAIL, NTPC]);
    d.contracts(today(), &[SAIL_FIVE, NTPC]);
    std::fs::write(contracts_path(&d.0, back(1)), "[{").expect("write");
    let (r, _) = d.evaluate(&Prices::Off);
    assert_eq!(r.compared_with.as_deref(), Some("2026-12-22"));
    assert!(r.detail.contains("2 sessions back"), "{}", r.detail);
    assert_eq!(kinds(&r, "SAIL"), [ChangeKind::SplitLike]);
}

/// Monday after a weekend download: Sunday's file already holds the split, so
/// only Friday's can show it.
#[test]
fn test_earlier_sessions_skips_a_weekend_file() {
    let monday = NaiveDate::from_ymd_opt(2026, 12, 21).expect("date");
    let s = earlier_sessions(monday, &weekday);
    assert_eq!(s.first().copied(), NaiveDate::from_ymd_opt(2026, 12, 18));
    assert_eq!(s.len(), 5);
    assert!(s.iter().all(|d| weekday(*d)));
    assert_eq!(coming_until(today(), &weekday), back(-5));
    assert_eq!(coming_until(today(), &|_| false), today());
}

fn action_file(fetched: &str, rows: &[&str]) -> String {
    let mut t = format!(
        "brutex-reference 1\ntable corporate_actions\ngeneration 1\nsource test\n\
         source_sha256 -\nfetched {fetched}\nstatus sourced\ndecision D-1\n\
         columns symbol|isin|ex_date|kind|num|den|tag|after|evidence\n"
    );
    for r in rows {
        t.push_str(&format!("row {r}\n"));
    }
    t.push_str(&format!("rows {}\n", rows.len()));
    t
}

/// The checksum itself is tested with its reader; here only what a list that
/// is damaged, or not there, does to the day.
#[test]
fn test_ex_dates_a_refused_list_is_said_and_changes_nothing() {
    let d = split_day("exrefused");
    std::fs::write(d.0.join(ACTION_FILE), action_file("2026-12-23", &[])).expect("write");
    let (r, _) = d.evaluate(&Prices::Pending);
    assert_eq!(r.ex_date_list, SideState::Refused);
    assert!(
        r.detail.contains("ex-date list was refused"),
        "{}",
        r.detail
    );
    assert_eq!(kinds(&r, "SAIL"), [ChangeKind::SplitLike]);
}

#[test]
fn test_ex_dates_marks_today_shows_what_comes_and_leaves_dividends_alone() {
    let rows = [
        // Known by its ISIN only: the list spells the name another way.
        "SAIL LTD|INE114A01011|2026-12-24|bonus|5|4|nse|-|c1",
        "NTPC|-|2026-12-24|dividend|1|1|nse|-|c2",
        "NTPC|-|2026-12-28|split|2|1|nse|-|c3",
        "NTPC|-|2026-12-23|split|2|1|nse|-|old",
        "NTPC|-|2027-01-20|split|2|1|nse|-|far",
        "NOTHERE|-|2026-12-24|split|2|1|nse|-|c4",
    ];
    let body = action_file("2026-12-23", &rows);
    // `sha256sum` of exactly that text; a changed row needs a new one.
    let sum = "61a22511e34c66ad132888c1148666bbaf620ae5a9784ab7de20de906524c7ad";
    let d = Dir::new("exdates");
    std::fs::write(d.0.join(ACTION_FILE), format!("{body}sha256 {sum}\n")).expect("write");
    d.contracts(back(1), &[SAIL, NTPC]);
    d.contracts(today(), &[SAIL, NTPC]);
    d.shares(back(1), &SHARES);
    d.shares(today(), &SHARES);
    let (r, _) = d.evaluate(&Prices::Pending);
    assert_eq!(r.ex_date_list, SideState::Ready, "{}", r.detail);
    assert_eq!(kinds(&r, "SAIL"), [ChangeKind::ExDate]);
    assert!(kinds(&r, "NTPC").is_empty());
    assert_eq!(r.not_comparable, [(102, 1)]);
    let coming: Vec<(&str, &str)> = r
        .coming_ex_dates
        .iter()
        .map(|c| (c.symbol.as_str(), c.kind.as_str()))
        .collect();
    assert_eq!(
        coming,
        [("NTPC", "dividend"), ("SAIL", "bonus"), ("NTPC", "split")]
    );
}

#[test]
fn test_look_saves_once_and_works_again_only_on_a_change() {
    let d = split_day("look");
    let cfg = OvernightCheckConfig::default();
    let g = super::super::default_gate();
    g.set_blocking(true);
    let mut day = Day::new(today(), &cfg);
    let file = d.0.join(overnight_record_file_name("2026-12-24"));
    day.look(&d.0, &weekday, &cfg, g, at(8, 40));
    let read = || {
        let bytes = std::fs::read(&file).expect("record");
        parse_overnight_record(&bytes, "2026-12-24").expect("parses")
    };
    assert_eq!(read().updated_ist, "2026-12-24 08:40:00");
    assert_eq!(
        g.refuses(DAY_START + 34_000, 200, FNO),
        Some(OvernightRefusal::Changed)
    );
    // Nothing changed: the file is not written again.
    day.look(&d.0, &weekday, &cfg, g, at(8, 41));
    assert_eq!(read().updated_ist, "2026-12-24 08:40:00");
    // A person clears it.
    std::fs::write(cleared_path(&d.0, today()), "SAIL\n").expect("write");
    day.look(&d.0, &weekday, &cfg, g, at(8, 42));
    assert!(read().names[0].cleared);
    assert_eq!(g.refuses(DAY_START + 34_000, 200, FNO), None);
}

/// Regression (2026-12-24 audit): a restart the same day started the price
/// check over and wrote an empty answer over the saved one, so a split share
/// showed its false fall again whenever the database could not answer.
#[test]
fn test_look_after_a_restart_keeps_the_price_findings() {
    let d = split_day("restart");
    let cfg = OvernightCheckConfig {
        price_check: true,
        ..OvernightCheckConfig::default()
    };
    let g = super::super::default_gate();
    g.set_blocking(true);
    let read = || {
        let bytes = std::fs::read(d.0.join(overnight_record_file_name("2026-12-24")));
        parse_overnight_record(&bytes.expect("record"), "2026-12-24").expect("parses")
    };
    // Before the prices are read there is nothing to go on with.
    let mut day = Day::open(today(), &d.0, &cfg);
    day.look(&d.0, &weekday, &cfg, g, at(8, 40));
    assert_eq!(
        Day::open(today(), &d.0, &cfg).prices,
        Prices::Pending,
        "a record without prices is asked for again"
    );
    // SAIL's close was rescaled by the broker; NTPC fell 30% unexplained.
    let lines = vec![
        line(102, 1_000.0, 200.0, 203.0),
        line(103, 300.05, 300.05, 210.0),
        PriceLine {
            id: 104,
            ours: None,
            close: Some(5.0),
            open: None,
        },
    ];
    day.prices = Prices::Ready(lines.clone());
    day.look(&d.0, &weekday, &cfg, g, at(9, 17));
    let before = read();
    assert_eq!(kinds(&before, "NTPC"), [ChangeKind::PriceJump]);
    assert!(before.not_comparable.is_empty(), "the change is a true one");

    // The restarted app, with no database to ask.
    let mut again = Day::open(today(), &d.0, &cfg);
    assert_eq!(again.prices, Prices::Ready(lines));
    again.look(&d.0, &weekday, &cfg, g, at(13, 0));
    let after = read();
    assert_eq!(after.updated_ist, "2026-12-24 13:00:00");
    assert_eq!(after.names, before.names);
    assert_eq!(after.not_comparable, before.not_comparable);
    assert_eq!(
        (after.price_check, after.prices_unknown),
        (SideState::Ready, 1)
    );
    assert_eq!(
        g.refuses(DAY_START + 46_800, 300, FNO),
        Some(OvernightRefusal::Changed)
    );

    // Not used with the price check off, or for another day.
    let off = OvernightCheckConfig::default();
    assert_eq!(Day::open(today(), &d.0, &off).prices, Prices::Off);
    assert_eq!(Day::open(back(1), &d.0, &cfg).prices, Prices::Pending);
    let file = d.0.join(overnight_record_file_name("2026-12-24"));
    std::fs::write(file, "{").expect("write");
    assert_eq!(Day::open(today(), &d.0, &cfg).prices, Prices::Pending);
}

/// An evening restart builds the day's files again, and by then the vendor may
/// serve the next session's contracts. Neither day is judged on that file.
#[test]
fn test_look_an_evening_rewrite_is_never_compared() {
    let d = Dir::new("evening");
    let cfg = OvernightCheckConfig::default();
    let g = super::super::default_gate();
    let read = |date: &str| {
        let bytes = std::fs::read(d.0.join(overnight_record_file_name(date))).expect("record");
        parse_overnight_record(&bytes, date).expect("parses")
    };
    d.contracts(back(2), &[SAIL, NTPC]);
    d.contracts(back(1), &[SAIL, NTPC]);
    let mut yesterday = Day::new(back(1), &cfg);
    let at_yesterday = |h, m| back(1).and_hms_opt(h, m, 0).expect("time");
    yesterday.look(&d.0, &weekday, &cfg, g, at_yesterday(8, 40));
    assert_eq!(read("2026-12-23").state, OvernightState::Clean);
    // 20:00: yesterday's file is written over with today's split in it.
    d.contracts_at(back(1), EVENING, &[SAIL_FIVE, NTPC]);
    yesterday.look(&d.0, &weekday, &cfg, g, at_yesterday(20, 1));
    assert_eq!(read("2026-12-23").state, OvernightState::Clean);
    // This morning still sees the split, against yesterday morning's file.
    d.contracts(today(), &[SAIL_FIVE, NTPC]);
    Day::new(today(), &cfg).look(&d.0, &weekday, &cfg, g, at(8, 40));
    let r = read("2026-12-24");
    assert_eq!(r.compared_with.as_deref(), Some("2026-12-23"));
    assert_eq!(kinds(&r, "SAIL"), [ChangeKind::SplitLike]);
}

/// Only an evening file of the last session: it is not a base. An older
/// morning file is, and with none the day is not compared.
#[test]
fn test_keep_morning_files_takes_none_written_after_the_close() {
    let d = Dir::new("lateonly");
    let kept = d.0.join(KEPT_DIR);
    let last_second = KEPT_BEFORE_SECS_OF_DAY_IST - 1;
    d.contracts_at(back(1), KEPT_BEFORE_SECS_OF_DAY_IST, &[SAIL]);
    keep_morning_files(&d.0, &kept, &[today(), back(1)]).expect("keep");
    assert_eq!(read_contracts(&kept, back(1)), None);
    d.contracts_at(back(1), last_second, &[SAIL]);
    keep_morning_files(&d.0, &kept, &[today(), back(1)]).expect("keep");
    let held = read_contracts(&kept, back(1)).expect("kept");
    // A corrected file of the same morning replaces it; an evening one never.
    d.contracts(back(1), &[SAIL, NTPC]);
    keep_morning_files(&d.0, &kept, &[today(), back(1)]).expect("keep");
    let corrected = read_contracts(&kept, back(1)).expect("kept");
    assert_eq!((held.len(), corrected.len()), (20, 40));
    d.contracts_at(back(1), EVENING, &[SAIL]);
    keep_morning_files(&d.0, &kept, &[today(), back(1)]).expect("keep");
    assert_eq!(read_contracts(&kept, back(1)), Some(corrected));
    // Past the look back the link goes, the original stays.
    keep_morning_files(&d.0, &kept, &[back(-8)]).expect("keep");
    assert_eq!(read_contracts(&kept, back(1)), None);
    assert!(contracts_path(&d.0, back(1)).is_file());
}

/// An evening Muhurat session (18:00 to 19:00): the box starts at 17:00, so
/// its own morning files are written then and must still count as its files.
#[test]
fn test_kept_before_secs_follows_a_session_that_ends_later() {
    assert_eq!(kept_before_secs(None), KEPT_BEFORE_SECS_OF_DAY_IST);
    let evening = kept_before_secs(Some((64_800, 68_400)));
    assert!(ist_instant(today(), 61_500) < ist_instant(today(), evening));
    assert_eq!(evening, 68_400);
    // One over before 15:30 (a drill Saturday) changes nothing.
    assert_eq!(
        kept_before_secs(Some((33_300, 45_000))),
        KEPT_BEFORE_SECS_OF_DAY_IST
    );
}

#[test]
fn test_look_a_folder_it_cannot_write_is_tried_again() {
    let d = split_day("unsaved");
    let cfg = OvernightCheckConfig::default();
    let g = super::super::default_gate();
    let mut day = Day::new(today(), &cfg);
    let name = d.0.join(overnight_record_file_name("2026-12-24"));
    // A folder in the record's place: the rename cannot succeed.
    std::fs::create_dir_all(name.join("in the way")).expect("dir");
    day.look(&d.0, &weekday, &cfg, g, at(9, 11));
    assert!(!day.saved && day.warned_save);
    std::fs::remove_dir_all(&name).expect("clear");
    day.look(&d.0, &weekday, &cfg, g, at(9, 12));
    assert!(day.saved && name.is_file());
}

#[test]
fn test_look_reports_a_day_not_compared_once_after_the_deadline() {
    let d = Dir::new("late");
    let cfg = OvernightCheckConfig::default();
    let g = super::super::default_gate();
    let mut day = Day::new(today(), &cfg);
    day.look(&d.0, &weekday, &cfg, g, at(9, 9));
    assert!(!day.warned_late);
    day.look(&d.0, &weekday, &cfg, g, at(9, 10));
    assert!(day.warned_late);
}

#[test]
fn test_price_sql_is_bounded_and_parse_prices_reads_the_answer() {
    let w = Window {
        date: today(),
        from: OPEN_SECS,
        to: OPEN_SECS + PRICE_WINDOW_SECS,
    };
    let sql = price_sql("close, open", &[102, 103], w);
    assert!(sql.contains("ts >= '2026-12-24T09:15:00.000000Z'"), "{sql}");
    assert!(sql.contains("ts < '2026-12-24T09:30:00.000000Z'"), "{sql}");
    assert!(sql.contains("security_id IN (102,103)") && sql.contains("LIMIT 500"));
    let m = parse_prices(br#"{"dataset":[[102,1000.0,null],["x",1.0],[103]]}"#).expect("rows");
    assert_eq!(m.get(&102), Some(&vec![Some(1_000.0), None]));
    assert_eq!(m.get(&103), Some(&Vec::new()));
    assert_eq!(m.len(), 2);
    assert!(parse_prices(b"{\"error\":\"x\"}").is_err());
    assert!(parse_prices(b"<html>").is_err());
}

#[tokio::test]
async fn test_fetch_prices_puts_both_answers_together_and_reports_a_dead_database() {
    let app = axum::Router::new().route(
        "/exec",
        axum::routing::get(|uri: axum::http::Uri| async move {
            if uri.query().unwrap_or_default().contains("close") {
                r#"{"dataset":[[102,200.0,203.0]]}"#
            } else {
                r#"{"dataset":[[102,1000.0],[103,300.0]]}"#
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let url = format!("http://{}/exec", listener.local_addr().expect("addr"));
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let w = Window {
        date: today(),
        from: OPEN_SECS,
        to: OPEN_SECS + 1,
    };
    let got = fetch_prices(&url, &[102, 103], w, w).await.expect("prices");
    assert_eq!(got[0], line(102, 1_000.0, 200.0, 203.0));
    assert_eq!((got[1].ours, got[1].close), (Some(300.0), None));
    server.abort();
    assert!(
        fetch_prices("http://127.0.0.1:1/exec", &[102], w, w)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn test_wave58_try_prices_skips_cleanly_when_nse_equities_paused() {
    let d = split_day("quote73_paused");
    let cfg = OvernightCheckConfig {
        price_check: true,
        ..OvernightCheckConfig::default()
    };
    let cal = TradingCalendar::from_config(&tickvault_common::config::TradingConfig {
        market_open_time: "09:15:00".to_owned(),
        market_close_time: "15:30:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "16:00:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: Vec::new(),
        muhurat_trading_dates: Vec::new(),
        nse_mock_trading_dates: Vec::new(),
    })
    .expect("calendar builds");
    let mut day = Day::new(today(), &cfg);
    assert_eq!(day.prices, Prices::Pending);

    // Dead QuestDB URL proves zero HTTP requests are attempted when NSE_EQ is paused.
    try_prices_with_nse_eq_enabled(
        &mut day,
        &d.0,
        "http://127.0.0.1:1/exec",
        &cal,
        at(9, 17),
        false,
    )
    .await;
    assert_eq!(day.prices, Prices::Off);
    assert_eq!(day.price_tries, 0);

    // Subsequent polls stay no-ops with zero retries.
    try_prices_with_nse_eq_enabled(
        &mut day,
        &d.0,
        "http://127.0.0.1:1/exec",
        &cal,
        at(9, 20),
        false,
    )
    .await;
    assert_eq!(day.prices, Prices::Off);
    assert_eq!(day.price_tries, 0);

    // Contract comparison still succeeds normally while price_check records SideState::Off.
    let g = super::super::default_gate();
    day.look(&d.0, &weekday, &cfg, g, at(9, 17));
    let bytes = std::fs::read(d.0.join(overnight_record_file_name("2026-12-24"))).expect("record");
    let rec = parse_overnight_record(&bytes, "2026-12-24").expect("parses");
    assert_eq!(rec.price_check, SideState::Off);
    assert_eq!(kinds(&rec, "SAIL"), [ChangeKind::SplitLike]);
}

proptest! {
    /// The verdict follows the two limits exactly at any price, and a scale
    /// change of all three prices together never changes it.
    #[test]
    fn proptest_judge_follows_its_limits(price in 1_u32..200_000, bps in 0_u32..9_000, up in any::<bool>()) {
        let cfg = OvernightCheckConfig::default();
        let ours = f64::from(price);
        let sign = if up { 1.0 } else { -1.0 };
        let moved = ours * (1.0 + sign * f64::from(bps) / 10_000.0);
        let v = judge(&line(1, ours, moved, moved), &cfg).expect("verdict");
        prop_assert!(!v.jumped);
        // A hair either side of the limit is the float's own rounding.
        if bps.abs_diff(cfg.price_basis_limit_bps) > 1 {
            prop_assert_eq!(v.rescaled, bps > cfg.price_basis_limit_bps);
        }
        let v = judge(&line(1, ours, ours, moved), &cfg).expect("verdict");
        prop_assert!(!v.rescaled);
        if bps.abs_diff(cfg.price_jump_limit_bps) > 1 {
            prop_assert_eq!(v.jumped, bps > cfg.price_jump_limit_bps);
        }
    }

    /// No price that is missing, zero, negative or not a number is judged.
    #[test]
    fn proptest_judge_needs_three_real_prices(at in 0_usize..3, bad in prop_oneof![
        Just(None), Just(Some(0.0)), Just(Some(-1.0)), Just(Some(f64::NAN)), Just(Some(f64::INFINITY))
    ]) {
        let mut l = line(1, 100.0, 100.0, 100.0);
        match at {
            0 => l.ours = bad,
            1 => l.close = bad,
            _ => l.open = bad,
        }
        prop_assert_eq!(judge(&l, &OvernightCheckConfig::default()), None);
    }
}
