#![cfg(test)]
use super::*;

const DAY_NS: i64 = 1_779_321_600 * NANOS_PER_SEC;
const BOOT: i64 = DAY_NS + 39_600 * NANOS_PER_SEC; // 11:00 IST

fn row(signal: i64, seq: i64, at_secs: i64, event: &str) -> EventRow {
    EventRow {
        ts_ns: DAY_NS + at_secs * NANOS_PER_SEC,
        event: event.to_owned(),
        signal_id: signal,
        seq,
        recipe: "toy".to_owned(),
        recipe_version: 3,
        security_id: 42_001,
        segment: "NSE_FNO".to_owned(),
        symbol: "NIFTY-CE".to_owned(),
        side: "BUY".to_owned(),
        qty: 75,
        ..EventRow::default()
    }
}

fn decision(signal: i64, at: i64, side: &str, note: &str) -> EventRow {
    EventRow {
        side: side.to_owned(),
        reason: (!note.is_empty()).then(|| note.to_owned()),
        ..row(signal, 0, at, "decision")
    }
}

fn fill(signal: i64, at: i64, side: &str, qty: i64) -> EventRow {
    EventRow {
        side: side.to_owned(),
        fill_qty: Some(qty),
        ..row(signal, 4, at, "fill")
    }
}

fn key() -> InstrumentKey {
    InstrumentKey {
        security_id: 42_001,
        exchange_segment: 2,
    }
}

fn held(net: i64) -> HeldPosition {
    HeldPosition {
        key: key(),
        net_shares: net,
        avg_paise: Some(10_000),
    }
}

#[test]
fn test_begin_run_publish_pushed_and_take_keep_only_the_newest_run() {
    let h = Handback::default();
    assert_eq!(h.pushed(), 0);
    let first = h.begin_run(vec![held(75)]);
    let second = h.begin_run(vec![held(-75)]);
    let v = Verdict {
        gate: EntryGate::Open,
        trades: Vec::new(),
    };
    assert!(
        !h.publish(first, v.clone()),
        "an older run's verdict is refused"
    );
    assert!(h.publish(second, v.clone()));
    assert_eq!(h.pushed(), 3);
    assert_eq!(
        h.take(),
        vec![
            HandbackMsg::Positions(vec![held(-75)]),
            HandbackMsg::Verdict(v)
        ]
    );
    assert!(h.take().is_empty());
}

#[test]
fn test_install_handback_and_current_handback_share_one_mailbox() {
    let h = Arc::new(Handback::default());
    install_handback(Arc::clone(&h));
    assert!(Arc::ptr_eq(&h, &current_handback().expect("installed")));
}

#[test]
fn test_load_held_outside_without_a_readable_file_names_nothing() {
    let none = load_held_outside(&[], Path::new("/nonexistent/safety.json"), BOOT);
    assert!(none.is_empty());
}

#[test]
fn test_entry_note_exit_note_and_parse_note_round_trip() {
    assert_eq!(
        parse_note(Some(&entry_note(95.05, 120.0, 7))),
        OrderNote::Entry {
            stop_paise: Some(9_505),
            target_paise: Some(12_000)
        }
    );
    // No level, or one that is not a price, is none: never a stop at zero.
    for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        assert_eq!(
            parse_note(Some(&entry_note(bad, bad, 7))),
            OrderNote::Entry {
                stop_paise: None,
                target_paise: None
            }
        );
    }
    assert_eq!(parse_note(Some(&exit_note(None, 7))), OrderNote::Exit);
    for w in [OwedWhy::MissedStop, OwedWhy::LostExit] {
        let note = exit_note(Some(w), 0);
        assert!(note.ends_with(w.as_str()));
        assert_eq!(parse_note(Some(&note)), OrderNote::Exit);
    }
    assert_eq!(parse_note(None), OrderNote::Unknown);
    assert_eq!(parse_note(Some("something else")), OrderNote::Unknown);
}

/// The rule that chose a contract comes back with the trade, whatever else
/// the note says; a note without the underlying, or cut short, names nothing.
#[test]
fn test_rule_note_parse_rule_note_and_the_rule_of_an_open_trade() {
    let under = InstrumentKey {
        security_id: 2885,
        exchange_segment: 1,
    };
    let rule = ContractRule::parse("CE ATM").expect("rule");
    let note = format!(
        "{};{}spot=10000",
        entry_note(90.0, 0.0, 1),
        rule_note(rule, Some(under))
    );
    assert_eq!(parse_rule_note(Some(&note)), Some((under, rule)));
    for cut in 0..note.len() {
        let got = parse_rule_note(Some(&note[..cut]));
        assert!(got.is_none() || got == Some((under, rule)), "{cut}");
    }
    assert_eq!(rule_note(rule, None), "rule=CE ATM;");
    for none in [
        None,
        Some("rule=CE ATM;spot=1"),
        Some("exit_of_rule=CE ATM;under=2885/1;x"),
        Some("rule=CE DELTA 50;under=2885/1;x"),
    ] {
        assert_eq!(parse_rule_note(none), None);
    }
    let rows = [
        decision(1, 34_000, "BUY", &note),
        fill(1, 34_010, "BUY", 75),
    ];
    let trades = levels_for(&[held(75)], &read_records(&rows, BOOT));
    assert_eq!(trades[0].by_rule, Some((under, rule)));
    assert_eq!(trades[0].stop_paise, Some(9_000));
}

#[test]
fn test_read_records_follows_a_trade_through_adds_part_exits_and_a_flip() {
    let rows = vec![
        decision(1, 34_000, "BUY", "stop=90;target=120;intent=1"),
        fill(1, 34_010, "BUY", 75),
        decision(2, 34_100, "BUY", "stop=95;target=0;intent=2"),
        fill(2, 34_110, "BUY", 75),
        decision(3, 34_200, "SELL", "strategy;intent=3"),
        fill(3, 34_210, "SELL", 50),
        // The starting process's own fill is not the old book's.
        fill(9, 50_000, "BUY", 75),
    ];
    let r = read_records(&rows, BOOT);
    assert_eq!(r.net.get(&key()), Some(&100));
    let t = r.open.get(&key()).expect("open");
    assert_eq!((t.signal_id, t.next_seq), (1, 5));
    assert_eq!((t.stop_paise, t.target_paise), (Some(9_500), Some(12_000)));
    // The look-back for the raised stop starts where that stop was given.
    assert_eq!(t.levels_since_ns, DAY_NS + 34_110 * NANOS_PER_SEC);
    assert_eq!(t.contract, None, "no tick or lot size on the row: no guess");
    assert!(r.lost.is_empty());

    // Sold through zero: a new trade with its own levels.
    let mut rows = rows;
    rows.push(decision(4, 34_300, "SELL", "stop=130;target=80;intent=4"));
    rows.push(fill(4, 34_310, "SELL", 175));
    let r = read_records(&rows, BOOT);
    let t = r.open.get(&key()).expect("open");
    assert_eq!((t.signal_id, t.stop_paise), (4, Some(13_000)));
    // And closed: nothing is open.
    rows.push(fill(5, 34_400, "BUY", 75));
    let r = read_records(&rows, BOOT);
    assert!(r.open.is_empty());
    assert_eq!(r.net.get(&key()), Some(&0));
}

#[test]
fn test_compare_finds_every_way_a_book_and_its_rows_differ() {
    let r = read_records(&[fill(1, 34_000, "BUY", 75)], BOOT);
    assert!(compare(&[held(75)], &r).is_ok());
    assert!(compare(&[held(150)], &r).is_err(), "sizes differ");
    assert!(compare(&[held(-75)], &r).is_err(), "directions differ");
    assert!(compare(&[], &r).is_err(), "the book lost the trade");
    let none = read_records(&[], BOOT);
    assert!(compare(&[held(75)], &none).is_err(), "the rows lost it");
    assert!(compare(&[], &none).is_ok());
    // The same number on another segment is another instrument.
    let mut other = held(75);
    other.key.exchange_segment = 1;
    assert!(compare(&[other], &r).is_err());
    // A fill nobody can read is never taken as a match.
    for bad in [
        EventRow {
            segment: "NOWHERE".to_owned(),
            ..fill(1, 34_000, "BUY", 75)
        },
        EventRow {
            side: String::new(),
            ..fill(1, 34_000, "BUY", 75)
        },
        fill(1, 34_000, "BUY", 0),
        EventRow {
            security_id: -1,
            ..fill(1, 34_000, "BUY", 75)
        },
    ] {
        assert!(compare(&[], &read_records(&[bad], BOOT)).is_err());
    }
}

#[test]
fn test_levels_for_owes_a_lost_exit_only_when_it_closes_the_trade() {
    let mut rows = vec![
        decision(1, 34_000, "BUY", "stop=90;target=120;intent=1"),
        fill(1, 34_010, "BUY", 75),
        decision(2, 35_000, "SELL", "strategy;intent=2"),
    ];
    let r = read_records(&rows, BOOT);
    let l = levels_for(&[held(75)], &r);
    assert_eq!(l[0].owed, Some((OwedWhy::LostExit, 0)));
    assert_eq!(
        (l[0].stop_paise, l[0].target_paise),
        (Some(9_000), Some(12_000))
    );
    assert_eq!(l[0].opened_by, Some(("toy".to_owned(), 3)));
    // A part exit leaves the rest.
    rows[2].qty = 25;
    let r = read_records(&rows, BOOT);
    assert_eq!(
        levels_for(&[held(75)], &r)[0].owed,
        Some((OwedWhy::LostExit, 50))
    );
    // A lost order whose kind is unknown, or a lost entry, is not sent.
    for note in ["", "stop=90;target=0;intent=2"] {
        rows[2] = decision(2, 35_000, "SELL", note);
        let r = read_records(&rows, BOOT);
        assert_eq!(levels_for(&[held(75)], &r)[0].owed, None, "{note}");
    }
    // An exit lost in an earlier trade of the instrument is not sent against
    // the one open now, and neither is one on an instrument whose rows and
    // book differ.
    let old = [
        decision(1, 34_000, "BUY", ""),
        fill(1, 34_010, "BUY", 75),
        decision(2, 34_100, "SELL", "strategy;intent=2"),
        decision(3, 34_200, "SELL", "strategy;intent=3"),
        fill(3, 34_210, "SELL", 75),
        decision(4, 34_300, "BUY", "stop=90;target=120;intent=4"),
        fill(4, 34_310, "BUY", 75),
    ];
    let r = read_records(&old, BOOT);
    assert_eq!(r.lost.len(), 1);
    assert_eq!(levels_for(&[held(75)], &r)[0].owed, None);
    rows[2] = decision(2, 35_000, "SELL", "strategy;intent=2");
    let r = read_records(&rows, BOOT);
    assert_eq!(levels_for(&[held(150)], &r)[0].owed, None);
    // The entry's own tick and lot size come along.
    rows[0].tick_paise = Some(5);
    rows[0].lot_size = Some(75);
    let r = read_records(&rows, BOOT);
    let terms = levels_for(&[held(75)], &r)[0]
        .contract
        .clone()
        .expect("terms");
    assert_eq!((terms.tick_paise, terms.lot_size), (5, 75));
    // Rows that hold the other direction give no levels.
    let r = read_records(&rows[..2], BOOT);
    let l = levels_for(&[held(-75)], &r);
    assert_eq!((l[0].stop_paise, l[0].opened_by.clone()), (None, None));
}

fn reject(signal: i64, at: i64, reason: &str) -> EventRow {
    EventRow {
        reason: Some(reason.to_owned()),
        ..row(signal, 2, at, "reject")
    }
}

/// A long of 75 opened by order 1, and whatever came after.
fn opened_then(rest: &[EventRow]) -> Vec<EventRow> {
    let mut rows = vec![
        decision(1, 34_000, "BUY", "stop=90;target=120;intent=1"),
        fill(1, 34_010, "BUY", 75),
    ];
    rows.extend_from_slice(rest);
    rows
}

fn sell(signal: i64, at: i64, qty: i64, note: &str) -> EventRow {
    EventRow {
        qty,
        ..decision(signal, at, "SELL", note)
    }
}

fn owed_of(rows: &[EventRow], net: i64) -> Option<(OwedWhy, i64)> {
    let rec = read_records(rows, BOOT);
    assert!(compare(&[held(net)], &rec).is_ok());
    levels_for(&[held(net)], &rec)[0].owed
}

/// A clean stop writes a Reject on the exit it cut off; that exit is as owed
/// as the one a kill leaves with no last row, and no second closing row is
/// written for it. A real refusal, and an entry cut off, owe nothing.
#[test]
fn test_regression_an_exit_cut_off_by_a_clean_stop_is_owed_like_after_a_kill() {
    let exit = sell(2, 35_000, 75, "strategy;intent=2");
    let killed = opened_then(std::slice::from_ref(&exit));
    assert_eq!(owed_of(&killed, 75), Some((OwedWhy::LostExit, 0)));
    for reason in [
        crate::live_fill::chain::REASON_PROCESS_SHUTDOWN,
        "place_refused:rate;process_shutdown",
    ] {
        let stopped = opened_then(&[exit.clone(), reject(2, 35_001, reason)]);
        assert_eq!(owed_of(&stopped, 75), owed_of(&killed, 75), "{reason}");
        assert!(read_records(&stopped, BOOT).lost.is_empty(), "{reason}");
    }
    for reason in ["skip:late_price", "exit_without_position", "daily_reset"] {
        let refused = opened_then(&[exit.clone(), reject(2, 35_001, reason)]);
        assert_eq!(owed_of(&refused, 75), None, "{reason}");
    }
    let entry = opened_then(&[
        decision(2, 35_000, "BUY", "stop=95;target=0;intent=2"),
        reject(2, 35_001, "skip:process_shutdown"),
    ]);
    assert_eq!(owed_of(&entry, 75), None);
}

/// The exit a first start promised to send again is still owed at a second
/// one: it was written off as `lost_in_restart`, and the tries since were
/// refused. What a later try did sell is not asked for twice.
#[test]
fn test_regression_owed_keep_survives_a_second_restart_and_counts_what_was_sold() {
    let lost = |qty| sell(2, 35_000, qty, "strategy;intent=2");
    let written_off = reject(2, 36_000, REASON_LOST);
    let rows = opened_then(&[lost(75), written_off.clone()]);
    assert_eq!(owed_of(&rows, 75), Some((OwedWhy::LostExit, 0)));
    // Tried again and refused, before its size was known and after.
    let rows = opened_then(&[
        lost(25),
        written_off.clone(),
        sell(3, 36_010, 0, "restart:lost_exit"),
        reject(3, 36_010, "tick_gap"),
        sell(4, 36_030, 25, "restart:lost_exit"),
        reject(4, 36_050, "skip:late_price"),
    ]);
    assert_eq!(
        owed_of(&rows, 75),
        Some((OwedWhy::LostExit, 50)),
        "25 once, not once per try"
    );
    // A part of the next try filled, then all of it.
    let mut rows = rows;
    rows.push(sell(5, 36_100, 25, "restart:lost_exit"));
    rows.push(fill(5, 36_110, "SELL", 10));
    assert_eq!(owed_of(&rows, 65), Some((OwedWhy::LostExit, 50)));
    rows.push(sell(6, 36_200, 15, "restart:lost_exit"));
    rows.push(fill(6, 36_210, "SELL", 15));
    assert_eq!(owed_of(&rows, 50), None, "all 25 are sold");
    // Written off as lost, then its Fill row came out of a spill file: done.
    let rows = opened_then(&[lost(25), written_off, fill(2, 35_010, "SELL", 25)]);
    assert_eq!(owed_of(&rows, 50), None, "sold once, not asked for again");
    // A stop passed in the downtime closes everything, whatever was refused.
    let rows = opened_then(&[
        sell(3, 36_010, 0, "restart:missed_during_restart_stop"),
        reject(3, 36_010, "tick_gap"),
    ]);
    assert_eq!(owed_of(&rows, 75), Some((OwedWhy::LostExit, 0)));
    // Two exits the last process lost at once are both owed; one of them
    // running beside a third that filled is not paid by it.
    let rows = opened_then(&[
        sell(2, 35_000, 25, "strategy;intent=2"),
        sell(3, 35_005, 25, "strategy;intent=3"),
        fill(2, 35_030, "SELL", 25),
    ]);
    assert_eq!(owed_of(&rows, 50), Some((OwedWhy::LostExit, 25)));
}

/// A kill between the booking of an entry and its Fill row: the book holds
/// the trade, the rows only its decision. Its stop and target stand.
#[test]
fn test_regression_trade_of_an_entry_without_its_fill_row_keeps_its_levels() {
    let mut entry = decision(7, 38_000, "BUY", "stop=90;target=120;intent=1");
    entry.tick_paise = Some(5);
    entry.lot_size = Some(75);
    let old = decision(5, 37_000, "BUY", "stop=80;target=0;intent=0");
    let rows = [
        old,
        entry,
        sell(8, 38_001, 75, "stop=130;target=9;intent=2"),
    ];
    let rec = read_records(&rows, BOOT);
    let l = &levels_for(&[held(75)], &rec)[0];
    assert_eq!(
        (l.stop_paise, l.target_paise, l.owed),
        (Some(9_000), Some(12_000), None),
        "the newest entry on this side"
    );
    assert_eq!(l.opened_by, Some(("toy".to_owned(), 3)));
    assert_eq!(l.contract.as_ref().map(|c| c.lot_size), Some(75));
    let t = trade_of(&held(75), &rec).expect("found");
    assert_eq!(t.levels_since_ns, DAY_NS + 38_000 * NANOS_PER_SEC);
    // Its own rows are the better source when they are there.
    let rows = opened_then(&rows);
    let t = trade_of(&held(75), &read_records(&rows, BOOT)).expect("open");
    assert_eq!(t.signal_id, 1);
    // An entry on another contract says nothing about this trade.
    let mut other = held(75);
    other.key.security_id += 1;
    assert_eq!(trade_of(&other, &rec), None);
}

/// Late rows are waited for from the first read that works, and again while
/// order rows still wait on disk, not from the start of the process.
#[test]
fn test_regression_settle_clock_on_read_starts_at_the_first_good_read() {
    let t0 = tokio::time::Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let mut clock = SettleClock::default();
    assert_eq!(clock.on_read(at(600), true), 0, "the database came back");
    assert_eq!(clock.on_read(at(660), true), 0, "rows still on disk");
    assert_eq!(clock.on_read(at(720), false), 60);
    assert_eq!(clock.on_read(at(750), false), SETTLE_SECS);
    // So the finished round trip whose rows are still on disk is not lost.
    let rows = [
        decision(1, 34_000, "BUY", "stop=90;target=120;intent=1"),
        sell(2, 35_000, 75, "strategy;intent=2"),
    ];
    let settled = SettleClock::default().on_read(at(600), false);
    assert!(matches!(judge(&rows, &[], BOOT, settled), Step::Wait(..)));
}

/// Entries do not wait a slow round more when the rows came back late and
/// only their wait is left.
#[test]
fn test_next_read_secs_is_slow_only_when_nothing_is_about_to_settle() {
    assert_eq!(next_read_secs(0, SETTLE_SECS, false), POLL_FAST_SECS);
    assert_eq!(next_read_secs(600, 0, false), POLL_FAST_SECS);
    assert_eq!(next_read_secs(600, 0, true), POLL_SLOW_SECS);
    assert_eq!(next_read_secs(600, SETTLE_SECS, false), POLL_SLOW_SECS);
}

/// A start with the database down tells the difference once; when the rows
/// come back, a trade they explain gets its stop although another trade's
/// book and rows never agree.
#[tokio::test(start_paused = true)]
async fn test_regression_told_next_gives_levels_again_when_a_later_read_has_them() {
    let mut other = held(75);
    other.key.security_id += 1;
    let both = vec![other, held(75)];
    let mut told = Told::default();
    let down = || Step::Wait("down".to_owned(), None);
    assert_eq!(told.next(down(), &both, SETTLE_SECS - 1), Act::Wait);
    let Act::Tell { differs, .. } = told.next(down(), &both, SETTLE_SECS) else {
        panic!("told once"); // APPROVED: test
    };
    assert_eq!(differs.as_deref(), Some("down"));
    assert_eq!(told.next(down(), &both, 200), Act::Wait);

    let rows = opened_then(&[]);
    let step = || judge(&rows, &both, BOOT, 10_000);
    let Act::Tell {
        rec,
        matched,
        differs,
    } = told.next(step(), &both, 300)
    else {
        panic!("the levels are news"); // APPROVED: test
    };
    assert_eq!((matched, differs.clone()), (false, None), "logged once");
    let handback = Arc::new(Handback::default());
    let run = handback.begin_run(both.clone());
    let _positions = handback.take();
    let job = RecordsJob {
        handback: Arc::clone(&handback),
        run,
        exec_url: "http://127.0.0.1:1/exec".to_owned(),
        events: None,
        held: both.clone(),
        boot_ist_ns: BOOT,
    };
    tell(&job, &rec, matched, differs).await;
    let Some(HandbackMsg::Verdict(v)) = handback.take().into_iter().next() else {
        panic!("a verdict"); // APPROVED: test
    };
    assert_eq!(v.gate, EntryGate::Refuse(REASON_BOOK_DIFFERS));
    assert_eq!(v.trades[0].stop_paise, None);
    assert_eq!(v.trades[1].stop_paise, Some(9_000));
    assert_eq!(told.next(step(), &both, 360), Act::Wait, "nothing new");
    assert_eq!(told.next(down(), &both, 420), Act::Wait);
}

/// A packet with an old trade time goes to `tick_quotes`, the vendor's new
/// day low with it. One lower than the low `ticks` showed proves the price
/// was there; the table alone, or the same low, proves nothing.
#[test]
fn test_regression_look_back_quotes_sql_and_seen_and_find_a_low_only_quotes_show() {
    let sql = look_back_quotes_sql(42_001, ExchangeSegment::NseFno, 60);
    assert!(sql.contains("FROM tick_quotes WHERE security_id = 42001 AND segment = 'NSE_FNO'"));
    assert!(sql.contains("feed = 'dhan'"));
    // An old trade's price is not one since the levels were given.
    assert_eq!(
        sql.matches("WHEN exchange_timestamp > '1970-01-01T00:01:00.000000Z' THEN ltp")
            .count(),
        2
    );
    let body = |cells: &str| parse_look_back(&format!(r#"{{"dataset":[[{cells}]]}}"#));
    let ticks = body(r#"95.0,101.0,94.0,94.0,130.0,130.0,"2026-05-21T10:40:00.000000Z""#);
    let ticks = ticks.expect("parse");
    let quotes = body(r#"null,null,88.0,88.0,130.0,130.0,"2026-05-21T11:00:05.000000Z""#);
    let quotes = quotes.expect("parse");
    assert_eq!((ticks.low_paise, quotes.low_paise), (Some(9_500), None));
    for both in [ticks.and(quotes), quotes.and(ticks)] {
        assert_eq!(
            (both.low_paise, both.high_paise),
            (Some(8_800), Some(10_100))
        );
        assert_eq!(both.newest_secs, quotes.newest_secs, "a quote is a new row");
    }
    assert_eq!(ticks.and(ticks), ticks);
    assert_eq!(ticks.and(Seen::default()), ticks);
}

/// Serves the two look-back replies until the test ends; `quotes = None`
/// refuses that query.
async fn look_back_stub(ticks: String, quotes: Option<String>) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let url = format!("http://{}/exec", listener.local_addr().expect("addr"));
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut req = Vec::new();
            let mut buf = [0u8; 2_048];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match sock.read(&mut buf).await {
                    Ok(n) if n > 0 => req.extend_from_slice(&buf[..n]),
                    _ => break,
                }
            }
            let asks_quotes = String::from_utf8_lossy(&req).contains("tick_quotes");
            let reply = if asks_quotes {
                quotes.as_ref()
            } else {
                Some(&ticks)
            };
            let (status, body) = match reply {
                Some(b) => ("200 OK", b.as_str()),
                None => ("400 Bad Request", ""),
            };
            let out = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _sent = sock.write_all(out.as_bytes()).await;
        }
    });
    url
}

/// The look-back reads both tables; with `tick_quotes` unreadable it still
/// judges what `ticks` shows.
#[tokio::test]
async fn test_regression_look_back_closes_a_trade_on_a_low_only_tick_quotes_holds() {
    let reply = |low: &str| {
        format!(
            r#"{{"dataset":[[95.0,101.0,{low},{low},130.0,130.0,"2026-05-21T11:00:05.000000Z"]]}}"#
        )
    };
    for (quotes, want) in [
        (Some(reply("88.0")), Some((OwedWhy::MissedStop, 0))),
        (None, None),
    ] {
        let job = RecordsJob {
            handback: Arc::new(Handback::default()),
            run: 0,
            exec_url: look_back_stub(reply("94.0"), quotes).await,
            events: None,
            held: vec![held(75)],
            boot_ist_ns: BOOT,
        };
        let rec = read_records(&opened_then(&[]), BOOT);
        let mut trades = levels_for(&job.held, &rec);
        look_back(&job, &rec, &mut trades).await;
        assert_eq!(trades[0].owed, want);
    }
}

/// The quotes of such a day are not in the table, so the look-back cannot
/// read them and must not pass for a whole one.
#[test]
fn test_regression_quotes_kept_in_the_recording_only_are_named_by_the_look_back() {
    // 2 January 1999; its own day, so no other test meets the file.
    const SINCE: i64 = 10_593 * SECS_PER_DAY + 36_000;
    assert!(!quotes_left_out(SINCE));
    let dir = Path::new(tickvault_storage::raw_only::RAW_ONLY_STATE_DIR);
    std::fs::create_dir_all(dir).expect("folder");
    let record = dir.join("tick_quotes-1999-01-02");
    std::fs::write(&record, "1999-01-01").expect("record");
    let left_out = quotes_left_out(SINCE);
    let _ = std::fs::remove_file(&record);
    assert!(left_out);
    assert!(!quotes_left_out(SINCE + SECS_PER_DAY));
}

/// Only a spill file written since the levels were given can hide a price
/// from the look-back.
#[test]
fn test_prices_on_disk_counts_files_written_since_the_levels() {
    let dir = std::env::temp_dir().join(format!("tv-look-back-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let now = crate::live_fill::wall_ist_ns();
    let hour = 3_600 * NANOS_PER_SEC;
    assert!(!prices_on_disk(&dir, now - hour), "an empty folder");
    std::fs::write(dir.join("ticks-dhan-1.ilp"), b"x").expect("write");
    assert!(prices_on_disk(&dir, now - hour));
    assert!(!prices_on_disk(&dir, now + hour), "written before them");
    assert!(!prices_on_disk(Path::new("/nonexistent/spill"), now));
    let _cleaned = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_judge_waits_for_late_rows_before_it_calls_an_order_lost() {
    let rows = vec![decision(1, 34_000, "BUY", "stop=90;target=120;intent=1")];
    assert!(matches!(judge(&rows, &[], BOOT, 5), Step::Wait(..)));
    let Step::Ready(r) = judge(&rows, &[], BOOT, SETTLE_SECS) else {
        panic!("settled"); // APPROVED: test
    };
    assert_eq!(r.lost.len(), 1);
    assert_eq!(r.lost[0].next_seq, 1);
    // A last row of any kind means it was not lost.
    for last in ["fill", "reject", "cancel"] {
        let mut rows = rows.clone();
        rows.push(EventRow {
            fill_qty: Some(75),
            ..row(1, 2, 60_000, last)
        });
        assert!(read_records(&rows, BOOT).lost.is_empty(), "{last}");
    }
    assert!(
        matches!(judge(&[], &[held(75)], BOOT, 10_000), Step::Wait(..)),
        "a book with no rows never opens the entries"
    );
}

#[test]
fn test_passed_long_and_short_stop_before_target() {
    let r = |lo, hi| (Some(lo), Some(hi));
    let levels = (Some(9_000), Some(12_000));
    assert_eq!(passed(true, levels, r(9_001, 11_999)), None);
    assert_eq!(passed(true, levels, r(9_000, 9_500)), Some(OwedWhy::Stop));
    assert_eq!(
        passed(true, levels, r(9_500, 12_000)),
        Some(OwedWhy::Target)
    );
    assert_eq!(passed(true, levels, r(8_000, 13_000)), Some(OwedWhy::Stop));
    let short = (Some(12_000), Some(9_000));
    assert_eq!(passed(false, short, r(9_001, 11_999)), None);
    assert_eq!(passed(false, short, r(10_000, 12_000)), Some(OwedWhy::Stop));
    assert_eq!(
        passed(false, short, r(9_000, 10_000)),
        Some(OwedWhy::Target)
    );
    assert_eq!(passed(true, (None, None), r(1, i64::MAX)), None);
    assert_eq!(passed(true, levels, (None, None)), None);
    assert_eq!(OwedWhy::Stop.missed(), OwedWhy::MissedStop);
    assert_eq!(OwedWhy::LostExit.missed(), OwedWhy::LostExit);
}

#[test]
fn test_look_back_sql_and_parse_look_back_use_a_new_day_low_only_when_it_moved() {
    let sql = look_back_sql(42_001, ExchangeSegment::NseFno, 0);
    assert!(sql.contains("security_id = 42001 AND segment = 'NSE_FNO' AND feed = 'dhan'"));
    assert!(sql.ends_with("ts > '1970-01-01T00:00:00.000000Z'"));
    let body = |cells: &str| format!(r#"{{"dataset":[[{cells}]]}}"#);
    // The day's low fell to 88 after the entry: traded there, though no tick
    // we stored shows it. The day's high never moved: it proves nothing.
    let s = parse_look_back(&body(
        r#"95.0,101.0,94.0,88.0,130.0,130.0,"2026-05-21T11:00:05.000000Z""#,
    ))
    .expect("parse");
    assert_eq!(s.low_paise, Some(8_800));
    assert_eq!(s.high_paise, Some(10_100));
    assert!(s.newest_secs.is_some());
    // No tick at all.
    let s = parse_look_back(&body("null,null,null,null,null,null,null")).expect("parse");
    assert_eq!(s, Seen::default());
    // A day low of zero (a packet without one) is not a price.
    let s = parse_look_back(&body("95.0,96.0,94.0,0.0,0.0,0.0,null")).expect("parse");
    assert_eq!((s.low_paise, s.high_paise), (Some(9_500), Some(9_600)));
    assert!(parse_look_back("nope").is_err());
    assert!(parse_look_back(r#"{"dataset":[]}"#).is_err());
    assert!(parse_look_back(&body("1.0")).is_err());
}

#[test]
fn test_bare_row_lost_row_restored_row_and_send_rows_are_writable() {
    use tickvault_storage::live_order_events_persistence::validate_live_order_event;
    let rows = vec![
        decision(1, 34_000, "BUY", "stop=90;target=120;intent=1"),
        fill(1, 34_010, "BUY", 75),
        decision(2, 35_000, "SELL", "strategy;intent=2"),
    ];
    let rec = read_records(&rows, BOOT);
    let lost = lost_row(&rec.lost[0], BOOT).expect("row");
    assert_eq!((lost.signal_id, lost.seq), (2, 1));
    assert_eq!(lost.event, LiveOrderEventKind::Reject);
    assert_eq!(lost.side, LiveOrderSide::Sell);
    assert_eq!(lost.reason.as_deref(), Some(REASON_LOST));
    let l = levels_for(&[held(75)], &rec);
    let kept = restored_row(&held(75), &rec, Some(&l[0]), BOOT, true).expect("row");
    assert_eq!((kept.signal_id, kept.qty), (1, 75));
    assert_eq!(
        kept.reason.as_deref(),
        Some("restored;verdict=match;rows=75;stop_paise=9000;target_paise=12000;owed=lost_exit")
    );
    let blank = bare_row(
        BOOT,
        LiveOrderEventKind::Position,
        (7, ExchangeSegment::NseEquity),
        -5,
    );
    assert_eq!((blank.side, blank.qty), (LiveOrderSide::Sell, 5));
    let all = [lost, kept, blank];
    for r in &all {
        assert!(validate_live_order_event(r).is_ok(), "{r:?}");
    }
    let (tx, mut rx) = mpsc::channel(2);
    send_rows(Some(&tx), all.clone());
    assert_eq!(rx.try_recv().ok().as_ref(), Some(&all[0]));
    assert!(rx.try_recv().is_ok());
    assert!(rx.try_recv().is_err(), "a full channel drops, never waits");
    send_rows(None, all);
}

/// Two trades held and no readable rows: the table's key has no contract in
/// it, so equal signal ids stored one Position row for both.
#[test]
fn test_regression_restored_rows_give_each_unmatched_trade_its_own_key() {
    let mut other = held(-50);
    other.key.security_id += 1;
    let both = [held(75), other];
    let rec = DayRecords::default();
    let levels = levels_for(&both, &rec);
    let rows = restored_rows(&both, &levels, &rec, BOOT, false);
    assert_eq!(rows.len(), 2);
    let key = |r: &LiveOrderEvent| (r.ts_ist_nanos, r.signal_id, r.event, r.seq, r.feed);
    assert_ne!(key(&rows[0]), key(&rows[1]));
    assert_eq!((rows[0].qty, rows[1].qty), (75, 50));
}

#[test]
fn test_ist_date_is_the_ist_day() {
    assert_eq!(ist_date(DAY_NS), ist_date(BOOT));
    assert_ne!(ist_date(DAY_NS), ist_date(DAY_NS - 1));
}

/// While the rows cannot be read, entries stay blocked: no verdict is ever
/// handed over.
#[tokio::test(start_paused = true)]
async fn test_run_records_check_never_opens_entries_when_rows_cannot_be_read() {
    let h = Arc::new(Handback::default());
    let run = h.begin_run(Vec::new());
    let _positions = h.take();
    let job = RecordsJob {
        handback: Arc::clone(&h),
        run,
        exec_url: "http://127.0.0.1:1/exec".to_owned(),
        events: None,
        held: Vec::new(),
        boot_ist_ns: crate::live_fill::wall_ist_ns(),
    };
    let r = tokio::time::timeout(Duration::from_secs(600), run_records_check(job)).await;
    assert!(r.is_err(), "it keeps trying");
    for m in h.take() {
        let HandbackMsg::Verdict(v) = m else { continue };
        assert_eq!(v.gate, EntryGate::Refuse(REASON_BOOK_DIFFERS));
    }
}

proptest::proptest! {
    /// Whatever the fills, the rows match exactly the book they add up to,
    /// and a trade is open exactly when shares are held.
    #[test]
    fn proptest_read_records_and_compare_agree_with_a_plain_sum(
        fills in proptest::collection::vec((proptest::bool::ANY, 1i64..500, 0u64..3), 0..60),
        off in -2i64..=2,
    ) {
        let mut sums: BTreeMap<InstrumentKey, i64> = BTreeMap::new();
        let rows: Vec<EventRow> = fills
            .iter()
            .zip(0i64..)
            .map(|((buy, qty, id), i)| {
                let k = InstrumentKey { security_id: *id, exchange_segment: 2 };
                *sums.entry(k).or_insert(0) += if *buy { *qty } else { -*qty };
                EventRow {
                    security_id: i64::try_from(*id).unwrap_or(0),
                    ..fill(i, 34_000 + i, if *buy { "BUY" } else { "SELL" }, *qty)
                }
            })
            .collect();
        let rec = read_records(&rows, BOOT);
        let book: Vec<HeldPosition> = sums
            .iter()
            .map(|(k, n)| HeldPosition { key: *k, net_shares: *n, avg_paise: None })
            .collect();
        proptest::prop_assert!(compare(&book, &rec).is_ok());
        for (k, n) in &sums {
            proptest::prop_assert_eq!(rec.open.contains_key(k), *n != 0);
        }
        if off != 0 && !book.is_empty() {
            let mut wrong = book;
            wrong[0].net_shares += off;
            proptest::prop_assert!(compare(&wrong, &rec).is_err());
        }
    }
}
