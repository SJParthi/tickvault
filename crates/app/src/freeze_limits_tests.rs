#![cfg(test)]
//! Tests of `freeze_limits`: the pure build, the folder read, the loader's
//! day and retry rules, and the paper order gate. The end-to-end paper arm
//! tests are in `order_runtime_live_fill`.

use super::*;
use tickvault_common::order_types::{OrderType, OrderValidity, ProductType, TransactionType};
use tickvault_trading::brutex_host::engine::Side;
use tickvault_trading::oms::freeze::FreezeLimit;
use tickvault_trading::oms::{OrderApiClient, OrderRateLimiter, TokenProvider};

struct NoToken;
impl TokenProvider for NoToken {
    fn get_access_token(&self) -> Result<secrecy::SecretString, OmsError> {
        Ok(secrecy::SecretString::from("paper"))
    }
}

fn oms() -> OrderManagementSystem {
    OrderManagementSystem::new(
        OrderApiClient::new(
            reqwest::Client::new(),
            "https://api.dhan.co/v2".to_owned(),
            "100".to_owned(),
        ),
        OrderRateLimiter::new(10),
        Box::new(NoToken),
        "100".to_owned(),
    )
}

/// The shipped calendar (tests run with the crate or the repo as cwd).
fn calendar() -> TradingCalendar {
    use figment::providers::{Format, Toml};
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
    let config: tickvault_common::config::ApplicationConfig = figment::Figment::new()
        .merge(Toml::file(path))
        .extract()
        .expect("base.toml");
    TradingCalendar::from_config(&config.trading).expect("calendar")
}

fn d(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").expect("test date")
}

fn contract(id: u64, exchange: &str, underlying: &str, expiry: u32, lot: u32) -> ContractRow {
    ContractRow {
        i: id,
        x: exchange.to_owned(),
        c: "OPTIDX".to_owned(),
        e: expiry,
        s: 100_000,
        l: "CE".to_owned(),
        u: underlying.to_owned(),
        z: lot,
    }
}

fn csv(rows: &[(&str, i64)]) -> String {
    let mut text = "S.No.,SYMBOL    ,VOL_FRZ_QTY    \n".to_owned();
    for (i, (symbol, units)) in rows.iter().enumerate() {
        text.push_str(&format!("{i},{symbol}   ,{units} \n"));
    }
    text
}

fn file(name: &str, text: String) -> (String, String) {
    (name.to_owned(), text)
}

const TABLE_HEAD: &str = "index\teffective_from\tfreeze_qty_units\texchange\n";

#[test]
fn test_ist_clock_turns_over_at_ist_midnight() {
    // 2026-01-05 18:29:59 UTC is 23:59:59 IST; one second later is the 6th.
    let utc = d("2026-01-05")
        .and_hms_opt(18, 29, 59)
        .expect("time")
        .and_utc()
        .timestamp();
    assert_eq!(ist_clock(utc), (d("2026-01-05"), 86_399));
    assert_eq!(ist_clock(utc + 1), (d("2026-01-06"), 0));
}

#[test]
fn test_csv_day_and_is_dated_table_read_only_their_own_names() {
    assert_eq!(csv_day("qtyfreeze-2026-01-05.csv"), Some(d("2026-01-05")));
    for bad in [
        "qtyfreeze.csv",
        "qtyfreeze-05-01-2026.csv",
        "qtyfreeze-2026-01-05.csv.tmp",
        "dated-nse.tsv",
    ] {
        assert_eq!(csv_day(bad), None, "{bad}");
    }
    assert!(is_dated_table("dated-nse.tsv"));
    assert!(!is_dated_table("nse.tsv"));
}

#[test]
fn test_assemble_builds_the_day_from_both_kinds_of_file() {
    let files = [
        file(
            "dated-bse.tsv",
            format!("{TABLE_HEAD}SENSEX\t2026-01-05\t90\tBSE_FNO\n"),
        ),
        file(
            "qtyfreeze-2026-01-05.csv",
            csv(&[("NIFTY", 300), ("SBIN", 9_000)]),
        ),
        file(
            "qtyfreeze-2026-01-12.csv",
            csv(&[("NIFTY", 200), ("SBIN", 9_000)]),
        ),
    ];
    let contracts = [
        contract(1, "NSE", "NIFTY", 20_260_113, 65),
        contract(1, "BSE", "SENSEX", 20_260_115, 20),
        contract(2, "NSE", "RENAMED", 20_260_127, 100),
        // Expired: not one of the day's contracts.
        contract(3, "NSE", "NIFTY", 20_260_106, 65),
        contract(4, "MCX", "GOLD", 20_260_127, 100),
    ];
    let (book, report) =
        assemble(&files, Vec::new(), &contracts, d("2026-01-12"), 35).expect("built");
    let nse = ExchangeSegment::NseFno;
    assert_eq!(book.limit(1, nse), FreezeLimit::Units(200));
    assert_eq!(
        book.limit(1, ExchangeSegment::BseFno),
        FreezeLimit::Units(90)
    );
    assert_eq!(book.limit(2, nse), FreezeLimit::Unknown);
    assert_eq!(book.limit(3, nse), FreezeLimit::Unknown);
    assert_eq!(report.build.contracts, 3);
    assert_eq!(report.build.unknown_symbols, vec!["RENAMED"]);
    assert_eq!(report.changed, vec!["NIFTY 300->200"]);
    assert_eq!(report.newest, d("2026-01-12"));
    assert!(!report.stale && report.skipped.is_empty());
    assert_eq!(report.used.len(), 3);
    // The day before the second file, its numbers are not used yet.
    let (book, _) = assemble(&files, Vec::new(), &contracts, d("2026-01-11"), 35).expect("built");
    assert_eq!(book.limit(1, nse), FreezeLimit::Units(300));
}

/// A broken or cut-short newer file is named and skipped, the last good one
/// is used; an old one is used and marked.
#[test]
fn test_assemble_keeps_the_last_good_file_and_marks_it_old() {
    let whole: Vec<(String, i64)> = (0..100).map(|i| (format!("S{i}"), 1_000)).collect();
    let rows = |n: usize| {
        whole[..n]
            .iter()
            .map(|(s, u)| (s.as_str(), *u))
            .collect::<Vec<_>>()
    };
    let files = [
        file("qtyfreeze-2026-01-05.csv", csv(&rows(100))),
        file("qtyfreeze-2026-01-06.csv", csv(&rows(79))),
        file("qtyfreeze-2026-01-07.csv", "<html>error</html>".to_owned()),
    ];
    let contracts = [contract(9, "NSE", "S99", 20_270_101, 10)];
    let (book, report) =
        assemble(&files, Vec::new(), &contracts, d("2026-02-09"), 35).expect("built");
    assert_eq!(
        book.limit(9, ExchangeSegment::NseFno),
        FreezeLimit::Units(1_000)
    );
    assert_eq!(report.skipped.len(), 2, "{:?}", report.skipped);
    assert!(report.skipped[0].contains("79 rows, the file before had 100"));
    assert!(!report.stale, "35 days");
    let (_, report) = assemble(&files, Vec::new(), &contracts, d("2026-02-10"), 35).expect("built");
    assert!(report.stale, "36 days");
}

/// Regression (2026-12-24): one fresh row of a dated table made a stock file
/// of almost seven months ago read as fresh.
#[test]
fn test_regression_a_fresh_dated_row_never_hides_an_old_or_missing_full_file() {
    let dated = file(
        "dated-nse.tsv",
        format!("{TABLE_HEAD}NIFTY\t2026-12-20\t1800\tNSE_FNO\n"),
    );
    let old = file(
        "qtyfreeze-2026-06-01.csv",
        csv(&[("NIFTY", 1_800), ("SBIN", 9_000)]),
    );
    let ahead = file(
        "qtyfreeze-2026-12-28.csv",
        csv(&[("NIFTY", 1_800), ("SBIN", 9_000)]),
    );
    let contracts = [contract(1, "NSE", "SBIN", 20_261_229, 750)];
    let load = |files: &[(String, String)], today: &str| {
        let (_, report) = assemble(files, Vec::new(), &contracts, d(today), 35).expect("built");
        report
    };
    let r = load(&[dated.clone(), old.clone()], "2026-12-24");
    assert_eq!(r.newest, d("2026-12-20"));
    assert!(r.stale, "the stock limits are of 1 June");
    assert_eq!(morning_of(r).newest_limit, d("2026-06-01"));
    // No full file at all: old, and named. One of a later day is not today's.
    for files in [vec![dated.clone()], vec![dated.clone(), ahead.clone()]] {
        let r = load(&files, "2026-12-24");
        assert!(r.stale && r.newest_daily.is_none());
        assert_eq!(r.skipped.len(), 1, "{:?}", r.skipped);
        assert!(r.skipped[0].contains("no usable qtyfreeze"));
    }
    // From its own day on it counts.
    let r = load(&[dated, old, ahead], "2026-12-28");
    assert!(!r.stale && r.skipped.is_empty());
    assert_eq!(r.newest_daily, Some(d("2026-12-28")));
}

#[test]
fn test_assemble_refuses_when_nothing_is_usable() {
    let live = [contract(1, "NSE", "NIFTY", 20_260_113, 65)];
    let good = [file("qtyfreeze-2026-01-12.csv", csv(&[("NIFTY", 200)]))];
    let day = d("2026-01-12");
    let why = |files: &[(String, String)], contracts: &[ContractRow], day| {
        assemble(files, vec!["x.csv: gone".to_owned()], contracts, day, 35).expect_err("refused")
    };
    assert!(why(&[], &live, day).contains("x.csv: gone"));
    assert!(why(&good, &live, d("2026-01-11")).contains("starts after today"));
    assert!(why(&good, &[], day).contains("no live F&O contract"));
}

#[test]
fn test_read_files_takes_the_newest_and_leaves_other_names() {
    let dir = std::env::temp_dir().join(format!("tv-freeze-limits-{}", std::process::id()));
    assert!(
        read_files(&dir).is_err(),
        "no folder is not an empty folder"
    );
    std::fs::create_dir_all(&dir).expect("dir");
    for day in 1..=(FILES_PER_KIND_MAX + 2) {
        std::fs::write(dir.join(format!("qtyfreeze-2026-01-{day:02}.csv")), "x").expect("write");
    }
    std::fs::write(dir.join("dated-nse.tsv"), "y").expect("write");
    std::fs::write(dir.join("notes.txt"), "z").expect("write");
    std::fs::create_dir_all(dir.join("dated-folder.tsv")).expect("dir");
    let (files, skipped) = read_files(&dir).expect("read");
    let names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names.len(), FILES_PER_KIND_MAX + 1, "{names:?}");
    assert_eq!(names[0], "qtyfreeze-2026-01-03.csv");
    assert_eq!(names.last(), Some(&"dated-nse.tsv"));
    assert_eq!(skipped.len(), 1, "{skipped:?}");
    // The whole load on that folder: nothing usable, said so.
    let why = load_day(&dir, d("1999-01-01"), 35).expect_err("no contract list");
    assert!(why.contains("contract list"), "{why}");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

/// Off: nothing is installed and nothing is read, ever.
#[tokio::test]
async fn test_start_and_tick_do_nothing_while_off() {
    let mut oms = oms();
    let cfg = FreezeLimitsConfig::default();
    let mut loader = FreezeLoader::start(&cfg, &mut oms, 0);
    loader.tick(&mut oms, &calendar(), 1_000_000_000).await;
    assert!(oms.freeze_book().is_none());
    assert!(loader.job.is_none());
}

/// On with no usable folder: entries stay refused, a retry comes a minute
/// later and not sooner, and a new day starts over.
#[tokio::test]
async fn test_tick_retries_each_minute_and_starts_over_at_midnight() {
    let mut oms = oms();
    let cfg = FreezeLimitsConfig {
        enabled: true,
        freeze_files_dir: "/nonexistent/tv-freeze".to_owned(),
        ..FreezeLimitsConfig::default()
    };
    // 2026-01-05 10:00:00 IST.
    let t0 = d("2026-01-05")
        .and_hms_opt(4, 30, 0)
        .expect("time")
        .and_utc()
        .timestamp();
    let cal = calendar();
    let mut loader = FreezeLoader::start(&cfg, &mut oms, t0);
    assert_eq!(oms.freeze_book().map(|b| b.day()), Some(d("2026-01-05")));
    loader.tick(&mut oms, &cal, t0).await;
    while !loader.job.as_ref().is_some_and(JoinHandle::is_finished) {
        tokio::task::yield_now().await;
    }
    loader.tick(&mut oms, &cal, t0 + 1).await;
    assert!(loader.failure_logged && !loader.loaded);
    assert!(loader.job.is_none(), "not sooner than a minute");
    loader.tick(&mut oms, &cal, t0 + LOAD_RETRY_SECS).await;
    assert!(loader.job.is_some());
    // The next day drops the old answer and loads at once.
    let next = t0 + SECS_PER_DAY;
    loader.tick(&mut oms, &cal, next).await;
    assert_eq!(oms.freeze_book().map(|b| b.day()), Some(d("2026-01-06")));
    assert!(!loader.failure_logged);
    // Before 09:00 a missing list is not reported.
    loader.note_failure("no list yet", REPORT_FROM_SECS_OF_DAY_IST - 1, &cal);
    assert!(!loader.failure_logged);
    // Nor on a weekend (2026-01-10 is a Saturday).
    let weekday = std::mem::replace(&mut loader.day, d("2026-01-10"));
    loader.note_failure("no list", REPORT_FROM_SECS_OF_DAY_IST, &cal);
    assert!(!loader.failure_logged);
    loader.day = weekday;
    loader.note_failure("no list yet", REPORT_FROM_SECS_OF_DAY_IST, &cal);
    assert!(loader.failure_logged);
}

fn execution(qty: i64, filled: i64, lot: u32) -> PaperExecution {
    PaperExecution {
        base: crate::live_fill::test_support::event(),
        next_seq: 2,
        security_id: 1,
        segment: ExchangeSegment::NseFno,
        side: Side::Buy,
        qty,
        lot_size: lot,
        limit_price: 101.0,
        filled_qty: filled,
        avg_price: 100.25,
        avg_price_paise: Some(10_025),
        exit: false,
    }
}

/// The day's book for contract 1 (`NIFTY`, lot 65) at `units`.
fn book(units: i64) -> Arc<FreezeBook> {
    let files = [file("qtyfreeze-2026-01-12.csv", csv(&[("NIFTY", units)]))];
    let contracts = [contract(1, "NSE", "NIFTY", 20_260_113, 65)];
    let (book, _) = assemble(&files, Vec::new(), &contracts, d("2026-01-12"), 35).expect("built");
    Arc::new(book)
}

#[test]
fn test_entry_block_names_the_reason_and_keeps_orders_for_exits() {
    let mut oms = oms();
    let x = execution(130, 130, 65);
    assert_eq!(entry_block(&mut oms, &x, 125), None, "off");
    oms.set_freeze_book(Arc::new(FreezeBook::empty(d("2026-01-12"))));
    assert_eq!(
        entry_block(&mut oms, &x, 0).as_deref(),
        Some("refused:freeze_limit_unknown")
    );
    oms.set_freeze_book(book(100));
    let why = entry_block(&mut oms, &x, 0).expect("130 above 65");
    assert!(
        why.starts_with("refused:above_freeze_limit;qty=130;"),
        "{why}"
    );
    oms.set_freeze_book(book(200));
    assert_eq!(entry_block(&mut oms, &x, 25), None);
    let left = oms.order_budget_left();
    let why = entry_block(&mut oms, &x, left).expect("all kept");
    assert!(why.starts_with("refused:orders_kept_for_exits;"), "{why}");
    assert_eq!(entry_block(&mut oms, &x, left - 1), None);
}

#[tokio::test]
async fn test_place_in_pieces_cuts_only_above_the_limit() {
    let mut oms = oms();
    let request = PlaceOrderRequest {
        security_id: 1,
        exchange_segment: ExchangeSegment::NseFno,
        transaction_type: TransactionType::Sell,
        order_type: OrderType::Limit,
        product_type: ProductType::Intraday,
        validity: OrderValidity::Day,
        quantity: 325,
        price: 100.0,
        trigger_price: 0.0,
        lot_size: 65,
        expiry_date: None,
    };
    let ids = place_in_pieces(&mut oms, request.clone())
        .await
        .expect("off");
    assert_eq!(ids.len(), 1);
    oms.set_freeze_book(book(140));
    let ids = place_in_pieces(&mut oms, request).await.expect("cut");
    let units: Vec<i64> = ids
        .iter()
        .filter_map(|id| oms.order(id).map(|o| o.quantity))
        .collect();
    assert_eq!(units, vec![130, 130, 65]);
}

#[test]
fn test_piece_of_shares_the_fill_out_in_order() {
    let mut x = execution(325, 195, 65);
    x.base.reason = Some("late_fill_ticks=2".to_owned());
    let mut left = x.filled_qty;
    let mut filled = Vec::new();
    for (i, units) in [130, 130, 65].into_iter().enumerate() {
        let p = piece_of(&x, i, 3, units, left);
        left -= p.filled_qty;
        filled.push(p.filled_qty);
        assert_eq!(p.qty, units);
        assert_eq!(p.base.qty, x.base.qty, "rows keep the whole order");
        assert_eq!(
            p.base.reason.as_deref(),
            Some(format!("late_fill_ticks=2;piece={}/3;units={units}", i + 1).as_str())
        );
    }
    assert_eq!(filled, vec![130, 65, 0]);
    x.base.reason = None;
    let p = piece_of(&x, 0, 2, 130, -5);
    assert_eq!(p.filled_qty, 0);
    assert_eq!(p.base.reason.as_deref(), Some("piece=1/2;units=130"));
}

#[test]
fn test_freeze_morning_reports_and_refuses_like_the_order_path() {
    let cfg = FreezeLimitsConfig {
        freeze_files_dir: "/no/such/folder".to_owned(),
        ..FreezeLimitsConfig::default()
    };
    assert!(freeze_morning(&cfg, d("2026-01-12")).is_err());
    let m = morning_of(LoadReport {
        skipped: vec!["a.csv: cut short".to_owned()],
        stale: true,
        newest: d("2026-01-01"),
        build: BuildReport {
            contracts: 10,
            covered: 8,
            unknown_total: 1,
            lot_above_freeze: vec!["SAIL".to_owned()],
            ..BuildReport::default()
        },
        ..LoadReport::default()
    });
    assert_eq!((m.contracts, m.with_limit, m.names_without), (10, 8, 1));
    assert!(m.stale && m.newest_limit == d("2026-01-01"));
    assert_eq!(
        m.problems,
        ["a.csv: cut short", "SAIL: one lot is above the limit"]
    );
}
