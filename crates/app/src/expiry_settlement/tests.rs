//! The whole path with the outside world faked: save, look up, wait, settle,
//! restart, send.

use super::*;
use tickvault_common::expiry_settlement_config::{ExitFeeCard, FinalPriceRow};
use tickvault_trading::safety_state::{
    PositionSnapshotEntry, RiskSafetySnapshot, TradingSafetyState,
};

const FNO: ExchangeSegment = ExchangeSegment::NseFno;
/// 2026-12-29 as an IST day ordinal.
const DAY: i64 = 20_816;
/// 2026-12-29 16:00 IST, nanoseconds.
const FOUR_PM: i64 = (DAY * DAY_SECS + 16 * 3_600) * NANOS_PER_SEC;

struct Fake {
    rows: Option<Vec<ContractRow>>,
    traded: Result<(i64, i64), String>,
}

impl Facts for Fake {
    fn contracts(&self, _day: NaiveDate) -> Option<Arc<Vec<ContractRow>>> {
        self.rows.clone().map(Arc::new)
    }

    async fn traded(
        &self,
        _day: NaiveDate,
        _security_id: u64,
        _segment: ExchangeSegment,
    ) -> Result<(i64, i64), String> {
        self.traded.clone()
    }

    async fn rows_saved(&self, _events: &mpsc::Sender<LiveOrderEvent>, _lost: u64) -> bool {
        true
    }
}

/// [`Fake`] with a writer that stores a row or does not, and that looks at
/// what the day's file says while the row is still on its way.
struct SlowWriter {
    facts: Fake,
    dir: PathBuf,
    stores: bool,
}

impl Facts for SlowWriter {
    fn contracts(&self, day: NaiveDate) -> Option<Arc<Vec<ContractRow>>> {
        self.facts.contracts(day)
    }

    async fn traded(
        &self,
        day: NaiveDate,
        security_id: u64,
        segment: ExchangeSegment,
    ) -> Result<(i64, i64), String> {
        self.facts.traded(day, security_id, segment).await
    }

    async fn rows_saved(&self, _events: &mpsc::Sender<LiveOrderEvent>, _lost: u64) -> bool {
        let on_disk = store::load_day(&self.dir, day()).expect("the day's file");
        assert!(
            on_disk.positions.iter().all(|p| !p.final_row_sent),
            "a stop now would lose the row for good"
        );
        self.stores
    }
}

fn day() -> NaiveDate {
    date_of(DAY).expect("date")
}

fn contract_row(i: u64, class: &str, leg: &str, expiry: u32) -> ContractRow {
    ContractRow {
        i,
        x: "NSE".to_owned(),
        c: class.to_owned(),
        e: expiry,
        s: 2_600_000,
        l: leg.to_owned(),
        u: "NIFTY".to_owned(),
        z: 75,
    }
}

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("tv-expiry-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn info(net_lots: i32, avg_entry_price: f64) -> PositionInfo {
    PositionInfo {
        net_lots,
        avg_entry_price,
        realized_pnl: 0.0,
        lot_size: 75,
    }
}

fn config(enabled: bool) -> ApplicationConfig {
    use figment::Figment;
    use figment::providers::{Format, Toml};
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
    let mut config: ApplicationConfig = Figment::new()
        .merge(Toml::file(path))
        .extract()
        .expect("base.toml parses");
    config.expiry_settlement.enabled = enabled;
    config
}

fn priced() -> ExpirySettlementConfig {
    ExpirySettlementConfig {
        enabled: true,
        final_prices: vec![FinalPriceRow {
            index: "NIFTY".to_owned(),
            expiry: "2026-12-29".to_owned(),
            price_paise: 2_613_625,
            source: "https://nsearchives.nseindia.com/x".to_owned(),
        }],
        exit_fee_cards: vec![ExitFeeCard {
            segment: "NSE_FNO".to_owned(),
            effective_from: "2026-04-01".to_owned(),
            valid_until: "2027-03-31".to_owned(),
            brokerage_paise_per_order: Some(2_000),
            exchange_paise_per_crore: Some(355_300),
            sebi_paise_per_crore: Some(1_000),
            stt_sell_paise_per_crore: Some(1_500_000),
            stt_exercise_paise_per_crore: Some(1_500_000),
            gst_bps: Some(1_800),
            unverified: String::new(),
            sources: vec!["test".to_owned()],
        }],
    }
}

#[test]
fn test_date_of_and_the_state_folder() {
    assert_eq!(day().to_string(), "2026-12-29");
    assert_eq!(date_of(i64::MAX), None);
    assert_eq!(
        state_dir(Path::new("data/state/trading-safety.state.json")),
        Path::new("data/state/expiry-settlement")
    );
}

#[test]
fn test_leftover_of_keeps_only_open_options_and_futures() {
    let bought = leftover_of(1, FNO, &info(3, 100.0)).expect("open");
    assert_eq!(
        (bought.net_shares, bought.entry_value_paise),
        (225, 2_250_000)
    );
    let sold = leftover_of(1, ExchangeSegment::BseFno, &info(-3, 100.0)).expect("open");
    assert_eq!((sold.net_shares, sold.entry_value_paise), (-225, 2_250_000));
    assert_eq!(leftover_of(1, FNO, &info(0, 100.0)), None);
    // The self-test's index position is not a contract that expires.
    assert_eq!(
        leftover_of(13, ExchangeSegment::IdxI, &info(1, 100.0)),
        None
    );
    for bad in [f64::NAN, f64::INFINITY, -1.0, 0.0, 1.0e300] {
        let p = leftover_of(1, FNO, &info(1, bad)).expect("still kept");
        assert_eq!(p.entry_value_paise, 0, "{bad}");
    }
    let huge = PositionInfo {
        lot_size: u32::MAX,
        ..info(i32::MIN, 1.0)
    };
    assert!(leftover_of(1, FNO, &huge).expect("kept").net_shares < 0);
}

#[test]
fn test_pass_allowed_only_outside_the_session_and_its_last_candles() {
    let at = |secs: i64| pass_allowed((DAY * DAY_SECS + secs) * NANOS_PER_SEC);
    assert!(at(0));
    assert!(at(32_399));
    assert!(!at(32_400));
    assert!(!at(56_999));
    assert!(at(57_000));
    assert!(at(57_600));
}

/// The reset saves what is open, under the day the book belongs to, and
/// nothing at all with the switch off.
#[test]
fn test_note_reset_saves_the_book_before_it_is_wiped() {
    let d = dir("reset");
    let safety = d.join("trading-safety.state.json");
    let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
    risk.record_fill_in_segment(41, FNO, 3, 100.0, 75);
    risk.record_fill_in_segment(42, FNO, 1, 50.0, 75);
    risk.record_fill_in_segment(42, FNO, -1, 60.0, 75);
    note_reset(&config(false), Some(&safety), &risk, DAY - 1);
    note_reset(&config(true), None, &risk, DAY - 1);
    assert!(
        store::saved_days(&state_dir(&safety))
            .expect("none")
            .is_empty()
    );
    note_reset(&config(true), Some(&safety), &risk, DAY - 1);
    let held = store::load_day(&state_dir(&safety), day()).expect("saved");
    assert_eq!(held.positions.len(), 1, "the closed one is not a leftover");
    let p = &held.positions[0];
    assert_eq!((p.security_id, p.net_shares), (41, 225));
    let _ = std::fs::remove_dir_all(&d);
}

/// The box died before the reset and started the next morning.
#[test]
fn test_note_not_carried_saves_an_unwiped_book_once() {
    let d = dir("not-carried");
    let safety = d.join("trading-safety.state.json");
    let tier = serde_json::json!({"used": 0, "window_start_secs": 0});
    let state = TradingSafetyState {
        schema_version: 1,
        ist_day_ordinal: DAY,
        reset_epoch: DAY - 1,
        saved_at_epoch_secs: 0,
        risk: RiskSafetySnapshot {
            total_realized_pnl: 0.0,
            halted: false,
            halt_reason: None,
            positions: vec![PositionSnapshotEntry {
                security_id: 41,
                exchange_segment: FNO,
                info: info(3, 100.0),
                mark_price: None,
            }],
            charges: Default::default(),
        },
        oms: serde_json::from_value(serde_json::json!({
            "order_budget": {"minute": tier, "hour": tier, "day": tier},
            "paper_order_counter": 0,
            "halt": null,
            "active_orders": [],
        }))
        .expect("an empty order side"),
    };
    let loaded = SafetyLoadOutcome::Loaded(Box::new(state));
    let on = config(true);
    // Still today's book: it is restored, not forgotten.
    note_not_carried(&on, &safety, &loaded, DAY - 1);
    note_not_carried(&on, &safety, &SafetyLoadOutcome::Absent, DAY);
    assert!(
        store::saved_days(&state_dir(&safety))
            .expect("none")
            .is_empty()
    );
    note_not_carried(&on, &safety, &loaded, DAY);
    note_not_carried(&on, &safety, &loaded, DAY + 1);
    let held = store::load_day(&state_dir(&safety), day()).expect("saved");
    assert_eq!(held.positions.len(), 1);
    let _ = std::fs::remove_dir_all(&d);
}

/// Three lots left after a part exit: no price at first, then the price is
/// typed in and the app is started again.
#[tokio::test]
async fn test_run_pass_waits_for_the_price_then_settles_after_a_restart() {
    let d = dir("pass");
    let open = vec![leftover_of(41, FNO, &info(3, 100.0)).expect("open")];
    store::add_to_day(&d, day(), FOUR_PM, open).expect("saved");
    let facts = Fake {
        rows: Some(vec![contract_row(41, "OPTIDX", "CE", 20_261_229)]),
        traded: Ok((14_000, 20_000)),
    };
    let (tx, mut rx) = mpsc::channel(8);
    let none = ExpirySettlementConfig::default();
    let mut memo = Memo::default();
    run_pass(&d, &none, &facts, Some(&tx), FOUR_PM, &mut memo).await;
    run_pass(&d, &none, &facts, Some(&tx), FOUR_PM, &mut memo).await;
    let waiting = rx.try_recv().expect("one awaiting row");
    assert_eq!(
        waiting.reason.as_deref(),
        Some("awaiting:final_price_missing")
    );
    assert_eq!((waiting.seq, waiting.qty), (0, 225));
    assert_eq!(waiting.symbol, "NIFTY-29Dec2026-26000-CE");
    assert_eq!(waiting.fill_price_paise, None);
    assert!(rx.try_recv().is_err(), "the awaiting row is sent once");
    assert!(memo.told.is_empty(), "not late yet");

    let next_day = FOUR_PM + NANOS_PER_SEC * DAY_SECS;
    run_pass(&d, &none, &facts, Some(&tx), next_day, &mut memo).await;
    assert!(memo.told.contains(&day()), "said once the next day");

    let mut memo = Memo::default();
    run_pass(&d, &priced(), &facts, Some(&tx), next_day, &mut memo).await;
    let row = rx.try_recv().expect("the result");
    assert_eq!(row.event, LiveOrderEventKind::Settle);
    assert_eq!((row.seq, row.signal_id), (1, waiting.signal_id));
    assert_eq!(row.side, LiveOrderSide::Sell);
    assert_eq!(
        (row.fill_qty, row.fill_price_paise),
        (Some(225), Some(13_625))
    );
    assert_eq!(row.avg_price_paise, Some(10_000));
    let fees = row.charges_paise.expect("fees known");
    let gross = 13_625 * 225 - 2_250_000;
    let reason = row.reason.as_deref().expect("reason");
    assert!(
        reason.starts_with("settled:intrinsic;final=2613625;"),
        "{reason}"
    );
    assert!(
        reason.ends_with(&format!("gross={gross};net={}", gross - fees)),
        "{reason}"
    );
    assert!(memo.finished.contains(&day()));
    // Done for good, in this process and in the next one.
    run_pass(&d, &none, &facts, Some(&tx), next_day, &mut Memo::default()).await;
    assert!(rx.try_recv().is_err());
    let _ = std::fs::remove_dir_all(&d);
}

/// The price is typed in a week later, long after the 1-second candles left
/// the database: the range read on the day settles it.
#[tokio::test]
async fn test_run_pass_settles_after_the_candles_are_gone() {
    let d = dir("gone");
    let open = vec![leftover_of(41, FNO, &info(1, 100.0)).expect("open")];
    store::add_to_day(&d, day(), FOUR_PM, open).expect("saved");
    let facts = |traded: Result<(i64, i64), &str>| Fake {
        rows: Some(vec![contract_row(41, "OPTIDX", "CE", 20_261_229)]),
        traded: traded.map_err(str::to_owned),
    };
    let none = ExpirySettlementConfig::default();
    let mut memo = Memo::default();
    let first = facts(Ok((9_000, 12_000)));
    run_pass(&d, &none, &first, None, FOUR_PM, &mut memo).await;
    // A later, narrower answer never makes the range kinder.
    let second = facts(Ok((9_500, 20_000)));
    run_pass(&d, &none, &second, None, FOUR_PM, &mut memo).await;
    let held = store::load_day(&d, day()).expect("kept");
    assert_eq!(held.positions[0].traded, Some((9_000, 20_000)));

    // Candles gone on the next day: the saved range is used.
    let mut early = held.clone();
    settle_day(
        &mut early,
        &priced(),
        &facts(Err(traded::NO_STORED_PRICE)),
        true,
    )
    .await;
    assert!(matches!(
        early.positions[0].state,
        LeftoverState::Settled { .. }
    ));
    // A database that is behind may still widen it, so that waits.
    let mut behind = held;
    settle_day(
        &mut behind,
        &priced(),
        &facts(Err("database_still_catching_up")),
        true,
    )
    .await;
    assert!(behind.positions[0].waits());

    let (tx, mut rx) = mpsc::channel(8);
    let week_later = FOUR_PM + 7 * NANOS_PER_SEC * DAY_SECS;
    let gone = facts(Err("must not be read again"));
    run_pass(&d, &priced(), &gone, Some(&tx), week_later, &mut memo).await;
    let row = rx.try_recv().expect("the result");
    assert_eq!((row.seq, row.fill_price_paise), (1, Some(9_000)));
    let _ = std::fs::remove_dir_all(&d);
}

/// Regression (2026-12-24): the result of a price typed in more than a week
/// late is a row of the old day, and the evening copy looked at the newest
/// seven days only. The day is named again once its row is handed over.
#[tokio::test]
async fn test_days_changed_within_names_an_old_day_settled_now() {
    let safety = dir("late").join("trading-safety.state.json");
    let d = state_dir(&safety);
    assert!(days_changed_within(&safety, 7).is_empty(), "no folder");
    let open = vec![leftover_of(41, FNO, &info(1, 100.0)).expect("open")];
    store::add_to_day(&d, day(), FOUR_PM, open).expect("saved");
    let facts = Fake {
        rows: Some(vec![contract_row(41, "OPTIDX", "CE", 20_261_229)]),
        traded: Ok((9_000, 12_000)),
    };
    let mut memo = Memo::default();
    let none = ExpirySettlementConfig::default();
    run_pass(&d, &none, &facts, None, FOUR_PM, &mut memo).await;
    // Ten days go by.
    let old = SystemTime::now() - Duration::from_secs(10 * 86_400);
    std::fs::File::options()
        .write(true)
        .open(store::day_path(&d, day()))
        .and_then(|f| f.set_modified(old))
        .expect("aged");
    assert!(days_changed_within(&safety, 7).is_empty());
    let (tx, mut rx) = mpsc::channel(8);
    let late = FOUR_PM + 10 * NANOS_PER_SEC * DAY_SECS;
    run_pass(&d, &priced(), &facts, Some(&tx), late, &mut memo).await;
    let row = rx.try_recv().expect("the result");
    assert_eq!(row.ts_ist_nanos, FOUR_PM + FINAL_ROW_LATER_NANOS);
    assert_eq!(days_changed_within(&safety, 7), vec![day()]);
    // Not a folder: none, never a stop of the evening copy.
    let file = dir("late-file");
    std::fs::create_dir_all(&file).expect("dir");
    std::fs::write(file.join(STATE_FOLDER), b"x").expect("file");
    assert!(days_changed_within(&file.join("s.json"), 7).is_empty());
    let _ = std::fs::remove_dir_all(&file);
    let _ = std::fs::remove_dir_all(safety.parent().expect("parent"));
}

/// An entry value that was never a price can never be settled: refused, not
/// left waiting for ever.
#[tokio::test]
async fn test_settle_day_refuses_an_unusable_entry() {
    let mut h = LeftoverDay {
        day: day(),
        saved_ist_nanos: FOUR_PM,
        positions: vec![leftover_of(41, FNO, &info(1, f64::NAN)).expect("open")],
    };
    let facts = Fake {
        rows: Some(vec![contract_row(41, "OPTIDX", "CE", 20_261_229)]),
        traded: Ok((1, 2)),
    };
    settle_day(&mut h, &priced(), &facts, true).await;
    let want = LeftoverState::Refused {
        why: "entry_price_unusable".to_owned(),
    };
    assert_eq!(h.positions[0].state, want);
}

/// A full or missing writer loses nothing: the row goes with a later pass.
#[tokio::test]
async fn test_run_pass_keeps_a_row_the_writer_had_no_room_for() {
    let d = dir("full");
    let open = [41, 42].map(|id| leftover_of(id, FNO, &info(1, 100.0)).expect("open"));
    store::add_to_day(&d, day(), FOUR_PM, open.to_vec()).expect("saved");
    let facts = Fake {
        rows: Some(vec![
            contract_row(41, "OPTSTK", "CE", 20_261_229),
            contract_row(42, "OPTIDX", "CE", 20_270_105),
        ]),
        traded: Err("unused".to_owned()),
    };
    let (tx, mut rx) = mpsc::channel(1);
    let mut memo = Memo::default();
    let cfg = priced();
    run_pass(&d, &cfg, &facts, None, FOUR_PM, &mut memo).await;
    assert!(memo.finished.is_empty());
    run_pass(&d, &cfg, &facts, Some(&tx), FOUR_PM, &mut memo).await;
    let row = rx.try_recv().expect("the refusal");
    assert_eq!(
        row.reason.as_deref(),
        Some("refused:stock_option_settles_in_shares")
    );
    assert_eq!((row.remainder_qty, row.charges_paise), (Some(75), None));
    // Next week's option did not expire and gets no row.
    assert!(rx.try_recv().is_err());
    assert!(memo.finished.contains(&day()));
    let _ = std::fs::remove_dir_all(&d);
}

/// Regression (2026-12-24): the result was saved as sent as soon as it was in
/// the writer's memory queue, so a stop in the next second lost it for good.
#[tokio::test]
async fn test_regression_a_row_not_seen_stored_is_sent_again() {
    let d = dir("not-stored");
    let open = vec![leftover_of(41, FNO, &info(3, 100.0)).expect("open")];
    store::add_to_day(&d, day(), FOUR_PM, open).expect("saved");
    let mut facts = SlowWriter {
        facts: Fake {
            rows: Some(vec![contract_row(41, "OPTIDX", "CE", 20_261_229)]),
            traded: Ok((14_000, 20_000)),
        },
        dir: d.clone(),
        stores: false,
    };
    let (tx, mut rx) = mpsc::channel(8);
    let cfg = priced();
    let mut memo = Memo::default();
    run_pass(&d, &cfg, &facts, Some(&tx), FOUR_PM, &mut memo).await;
    let first = rx.try_recv().expect("sent");
    assert_eq!(first.seq, 1);
    assert!(memo.finished.is_empty(), "not stored, so not done");
    let held = store::load_day(&d, day()).expect("kept");
    assert!(
        matches!(held.positions[0].state, LeftoverState::Settled { .. }),
        "the result itself is saved"
    );
    // The app was stopped with the row still in memory.
    facts.stores = true;
    let mut memo = Memo::default();
    run_pass(&d, &cfg, &facts, Some(&tx), FOUR_PM, &mut memo).await;
    let again = rx.try_recv().expect("sent again");
    assert_eq!(
        (again.ts_ist_nanos, again.signal_id, again.seq, again.reason),
        (first.ts_ist_nanos, first.signal_id, first.seq, first.reason),
        "the same key, so it replaces itself"
    );
    assert!(memo.finished.contains(&day()));
    run_pass(&d, &cfg, &facts, Some(&tx), FOUR_PM, &mut Memo::default()).await;
    assert!(rx.try_recv().is_err(), "stored: never again");
    let _ = std::fs::remove_dir_all(&d);
}

#[tokio::test]
async fn test_settle_day_waits_for_every_missing_fact() {
    let held = |id: u64| LeftoverDay {
        day: day(),
        saved_ist_nanos: FOUR_PM,
        positions: vec![leftover_of(id, FNO, &info(1, 100.0)).expect("open")],
    };
    let rows = vec![contract_row(41, "OPTIDX", "CE", 20_261_229)];
    let cases = [
        (41, None, Ok((1, 2)), "contract_file_missing"),
        (
            41,
            Some(rows.clone()),
            Err("database_still_catching_up".to_owned()),
            "database_still_catching_up",
        ),
        (41, Some(rows.clone()), Ok((0, 0)), "price_unusable"),
    ];
    for (id, rows, traded, why) in cases {
        let mut h = held(id);
        settle_day(&mut h, &priced(), &Fake { rows, traded }, true).await;
        let want = LeftoverState::Awaiting {
            why: why.to_owned(),
        };
        assert_eq!(h.positions[0].state, want);
    }
    // An id the day's file does not list is refused, never guessed.
    let mut h = held(99);
    let facts = Fake {
        rows: Some(rows),
        traded: Ok((1, 2)),
    };
    settle_day(&mut h, &priced(), &facts, true).await;
    let want = LeftoverState::Refused {
        why: "contract_not_in_the_day_file".to_owned(),
    };
    assert_eq!(h.positions[0].state, want);
}

/// The rows pass the table's own checks and fit its reason column even at the
/// extremes; a sold option closes with a buy.
#[test]
fn test_settle_row_is_always_storable() {
    use tickvault_storage::live_order_events_persistence::{
        LIVE_ORDER_EVENTS_REASON_MAX_CHARS, validate_live_order_event,
    };
    let mut p = leftover_of(41, FNO, &info(-3, 100.0)).expect("open");
    p.contract = find_contract(
        &[contract_row(41, "OPTIDX", "PE", 20_261_229)],
        41,
        FNO,
        day(),
    )
    .ok();
    let held = LeftoverDay {
        day: day(),
        saved_ist_nanos: FOUR_PM,
        positions: Vec::new(),
    };
    let worth = worth::Worth {
        basis: worth::Basis::WorstTraded,
        unit_paise: 1,
        final_price_paise: 999_999_999_999,
        intrinsic_paise: 999_999_999_999,
        worst_traded_paise: 999_999_999_999,
        gross_paise: -999_999_999_999_999,
        fees_paise: None,
        net_paise: None,
        fees_note: "sold_option_fees_not_priced".to_owned(),
    };
    for state in [
        LeftoverState::Saved,
        LeftoverState::RunsOn,
        LeftoverState::Settled { worth },
    ] {
        p.state = state;
        let row = settle_row(&held, 0, &p);
        assert_eq!(validate_live_order_event(&row), Ok(()));
        assert_eq!(row.side, LiveOrderSide::Buy);
        let reason = row.reason.expect("reason");
        assert!(
            reason.len() <= LIVE_ORDER_EVENTS_REASON_MAX_CHARS,
            "{reason}"
        );
    }
}

/// The three hooks sit where they must: the book is saved BEFORE it is wiped
/// and before a stale file's positions are dropped.
#[test]
fn test_the_order_runtime_saves_before_it_forgets() {
    let src = include_str!("../order_runtime.rs");
    let at = |needle: &str| {
        src.find(needle)
            .unwrap_or_else(|| panic!("order_runtime.rs lost `{needle}`"))
    };
    let run = at("async fn run_order_runtime(");
    let after = |needle: &str| {
        run + src[run..]
            .find(needle)
            .unwrap_or_else(|| panic!("run_order_runtime lost `{needle}`"))
    };
    assert!(after("expiry_settlement::note_reset(") < after("perform_daily_reset("));
    assert!(after("expiry_settlement::note_not_carried(") < after("= apply_safety_boot_outcome("));
    assert!(at("expiry_settlement::spawn(") < run);
}
