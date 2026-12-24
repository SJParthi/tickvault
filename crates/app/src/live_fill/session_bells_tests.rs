//! When a recipe's session may run, and what the order runtime is given.

use super::*;

const BLOCK: &str = r#","session":{"open":"09:15:00","close":"15:30:00",
    "last_own_order":"15:08:00","square_off":"15:10:00","last_candle":"drop",
    "min_coverage_bps":9000}"#;

fn setup(size: u32, block: &str) -> ChainSetup {
    let key = InstrumentKey {
        security_id: 7,
        exchange_segment: 2,
    };
    ChainSetup {
        recipe: serde_json::from_str(&format!(
            r#"{{"schema":"tickvault-strategy-recipe/1","name":"toy","version":4,
                "status":"approved","approved_by":"test",
                "approved_at_ist":"2026-05-21T08:00:00+05:30",
                "brutex_commit":"0000000000000000000000000000000000000000",
                "timeframes":["{size}s"],"settings":{{}},"backtest":{{}}{block}}}"#
        ))
        .expect("recipe"),
        snapshot: None,
        engine_frames_secs: vec![size],
        universe: vec![key],
        contracts: HashMap::from([(
            key,
            ContractSpec {
                tick_paise: 5,
                lot_size: 25,
                symbol: "X".to_owned(),
            },
        )]),
        trading_day: 20_594,
    }
}

#[test]
fn test_session_gate_off_runs_only_what_the_midnight_grid_cuts_right() {
    for size in [1, 5, 60, 180, 300, 900] {
        assert_eq!(session_gate(false, &setup(size, ""), None, 63), Ok(None));
    }
    for size in [120, 240, 600, 1_800, 3_600] {
        assert!(session_gate(false, &setup(size, ""), Some(false), 63).is_err());
    }
    // The recipe was tested with bells it would not get.
    assert!(session_gate(false, &setup(60, BLOCK), Some(false), 63).is_err());
}

#[test]
fn test_session_gate_on_needs_the_block_an_ordinary_day_and_a_calendar() {
    assert!(session_gate(true, &setup(60, ""), Some(false), 63).is_err());
    assert!(session_gate(true, &setup(60, BLOCK), Some(true), 63).is_err());
    assert!(session_gate(true, &setup(60, BLOCK), None, 63).is_err());
    let bad = BLOCK.replace("15:10:00", "15:00:00");
    assert!(session_gate(true, &setup(60, &bad), Some(false), 63).is_err());
    let p = session_gate(true, &setup(3_600, BLOCK), Some(false), 63)
        .expect("allowed")
        .expect("a plan");
    assert_eq!((p.trading_day, p.recipe_version), (20_594, 4));
    assert_eq!(p.square_off_sod, 54_600);
    assert_eq!(p.backstop_sod, 54_600 + 63 + 60);
    assert_eq!(p.contracts.len(), 1);
}

/// `[live_fill] session_bells` with `[live_fill.exit_watch]`: a recipe that
/// trades to 15:20 was closed at the watch's 15:10, with no word at the start.
#[test]
fn test_watch_fits_session_refuses_a_watch_that_closes_before_the_recipe() {
    let plan_to = |square_off: &str| {
        let block = BLOCK.replace("15:10:00", square_off);
        session_gate(true, &setup(60, &block), Some(false), 63).expect("allowed")
    };
    let off = LiveFillExitWatchConfig::default();
    let on = LiveFillExitWatchConfig {
        enabled: true,
        ..off
    };
    let late = plan_to("15:20:00");
    let why = watch_fits_session(late.as_ref(), &on).expect_err("15:10 is before 15:20");
    assert!(why.contains("15:10") && why.contains("15:20"), "{why}");
    assert_eq!(watch_fits_session(late.as_ref(), &off), Ok(()));
    let moved = LiveFillExitWatchConfig {
        square_off_secs_of_day_ist: 55_200,
        ..on
    };
    assert_eq!(watch_fits_session(late.as_ref(), &moved), Ok(()));
    // The recipe squares off first, or at the same second: nothing is cut.
    for at in ["15:09:00", "15:10:00"] {
        assert_eq!(watch_fits_session(plan_to(at).as_ref(), &on), Ok(()));
    }
    assert_eq!(watch_fits_session(None, &on), Ok(()), "no bells");
}

#[test]
fn test_date_of_day() {
    assert_eq!(date_of_day(0), chrono::NaiveDate::from_ymd_opt(1970, 1, 1));
    assert_eq!(
        date_of_day(20_594),
        chrono::NaiveDate::from_ymd_opt(2026, 5, 21)
    );
    assert_eq!(date_of_day(i64::MAX), None);
}
