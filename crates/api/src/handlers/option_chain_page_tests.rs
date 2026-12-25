//! Tests of the option chain pages.

use super::super::flow_page::{flow_list, flow_of};
use super::*;
use tickvault_common::moneyness::Moneyness;
use tickvault_common::option_chain::flow::FlowMinute;
use tickvault_common::option_chain::greeks::Greeks;
use tickvault_common::option_chain::{blank_row, publish_option_chain};

/// 24 Dec 2026, 09:05:07 on an IST clock.
const NOW_SECS: i64 = 1_798_103_107;
const NOW: i64 = NOW_SECS * NANOS_PER_SEC;

fn ban(state: &str, names: &[&str]) -> FnoBanView {
    FnoBanView {
        state: state.to_owned(),
        banned: names.iter().map(|n| (*n).to_owned()).collect(),
        text: "ban <text>".to_owned(),
    }
}

fn group(
    name: &str,
    kind: DerivativeKind,
    expiry_ymd: u32,
    rows: std::ops::Range<usize>,
) -> ChainGroup {
    ChainGroup {
        underlying: Arc::from(name),
        underlying_key: Some((13, 1)),
        option_segment: 2,
        kind,
        expiry_ymd,
        ends_ist_secs: Err(Unknown::NoClosingTime),
        spot_paise: None,
        spot_trade_ist_secs: None,
        at_the_money_paise: Err(Unknown::NoSpot),
        strikes_listed: 2,
        contracts_listed: 3,
        contracts_watched: 2,
        pcr: Pcr::default(),
        history: Arc::from([]),
        rows,
    }
}

/// A call and a put at 24,000 (fresh, and 48 s old), and a call alone at
/// 24,050 we do not listen to; then an index with no rows.
fn picture() -> ChainSnapshot {
    let mut call = blank_row(1, 2_400_000, OptionLeg::Ce);
    call.lot = Some(65);
    call.last_paise = Some(10_005);
    call.last_trade_ist_secs = Some(NOW_SECS - 600);
    call.bid_paise = Some(10_000);
    call.updated_ist_ns = Some(NOW - 2 * NANOS_PER_SEC);
    call.class = Moneyness::Atm;
    call.steps_from_money = Some(0);
    call.open_interest = OpenInterest::Held(1_234_500);
    call.open_interest_change = Ok(-650);
    call.day_volume = Some(1_300);
    call.greeks = Ok(Greeks {
        implied_volatility: 0.1234,
        delta: 0.5012,
        gamma: 0.00123,
        vega_per_vol_point: 12.345,
        theta_per_day: -8.5,
        rho_per_rate_point: 2.0,
        price_paise: 10_005,
        price_from: PriceFrom::Trade,
    });
    call.flow = Ok(FlowMinute {
        buyer: 650,
        seller: 1_300,
        not_known: 0,
    });
    let mut put = blank_row(2, 2_400_000, OptionLeg::Pe);
    put.updated_ist_ns = Some(NOW - 48 * NANOS_PER_SEC);
    put.open_interest = OpenInterest::NoneReported;
    put.steps_from_money = Some(-2);
    put.greeks = Err(Unknown::NoUsablePrice);
    let mut far = blank_row(3, 2_405_000, OptionLeg::Ce);
    far.watched = false;
    far.lot = Some(65);
    far.lot_in_doubt = true;
    ChainSnapshot {
        minute_ist_secs: 0,
        built_ist_ns: NOW,
        since_ist_ns: None,
        packets_missed: 0,
        unplaced: 0,
        old_after_secs: 5,
        groups: vec![
            group("M&M", DerivativeKind::Stock, 20_261_229, 0..3),
            group("NIFTY", DerivativeKind::Index, 20_261_229, 3..3),
            group("NIFTY", DerivativeKind::Index, 20_270_105, 3..3),
        ],
        rows: vec![call, put, far],
    }
}

/// The body lines of the `n`th table, headings left out.
fn table_lines(html: &str, n: usize) -> Vec<&str> {
    let table = html.split("<table>").nth(n + 1).expect("a table");
    let table = table.split("</table>").next().expect("its end");
    table.split("<tr").skip(3).collect()
}

/// How many columns a line covers.
fn width(line: &str) -> usize {
    line.split("<td")
        .skip(1)
        .map(|c| {
            c.split_once("colspan=\"")
                .and_then(|(_, n)| n.split('"').next()?.parse::<usize>().ok())
                .unwrap_or(1)
        })
        .sum()
}

#[test]
fn test_numbers_read_plainly_and_unknown_is_never_zero() {
    for (n, want) in [
        (0, "0"),
        (999, "999"),
        (1_000, "1,000"),
        (99_999, "99,999"),
        (100_000, "1,00,000"),
        (1_234_500, "12,34,500"),
        (12_345_678, "1,23,45,678"),
    ] {
        assert_eq!(grouped(n), want);
    }
    assert_eq!(grouped(u64::MAX), "1,84,46,74,40,73,70,95,51,615");
    assert_eq!(rupees(Some(5)), "0.05");
    assert_eq!(rupees(Some(-5)), "-0.05");
    assert_eq!(rupees(Some(2_400_050)), "24,000.50");
    assert_eq!(rupees(Some(i64::MIN)), "-92,23,37,20,36,85,47,758.08");
    assert_eq!((rupees(None), whole(None)), ("-".into(), "-".into()));
    assert_eq!(
        (signed(650), signed(-1_300), signed(0)),
        ("+650".into(), "-1,300".into(), "0".into())
    );
    assert_eq!(
        (fixed(f64::NAN, 2), fixed(1.005, 1)),
        ("-".into(), "1.0".into())
    );
    assert_eq!([fixed(-0.001, 2), fixed(-0.01, 2)], ["0.00", "-0.01"]);
    assert_eq!(
        [age(99), age(100), age(7_200)],
        ["99 s", "1 min", "2 h"].map(str::to_owned)
    );
    assert_eq!(expiry_text(20_261_229), "29 Dec 2026");
    assert_eq!(expiry_text(20_261_332), "20261332");
}

#[test]
fn test_steps_follow_brutex_spelling_and_star_an_uneven_list() {
    let mut row = blank_row(1, 100, OptionLeg::Ce);
    assert_eq!(steps(&row), "-");
    for (n, want) in [
        (0, "ATM"),
        (-2, "ITM-2"),
        (5, "OTM+5"),
        (i32::MIN, "ITM-2147483648"),
    ] {
        row.steps_from_money = Some(n);
        assert_eq!(steps(&row), want);
    }
    row.steps_from_money = Some(5);
    row.differs_from_grid = true;
    assert_eq!(steps(&row), "OTM+5*");
}

#[test]
fn test_lines_of_keeps_every_contract_once() {
    use OptionLeg::{Ce, Pe};
    // One pair, a call alone, a put alone, and two calls on one strike.
    let rows: Vec<ChainRow> = [
        (1, 100, Ce),
        (2, 100, Pe),
        (3, 200, Ce),
        (4, 300, Pe),
        (5, 400, Ce),
        (6, 400, Ce),
        (7, 400, Pe),
    ]
    .into_iter()
    .map(|(id, strike, leg)| blank_row(id, strike, leg))
    .collect();
    let id = |r: Option<&ChainRow>| r.map(|r| r.security_id);
    let got: Vec<_> = lines_of(&rows)
        .iter()
        .map(|l| (l.strike_paise, id(l.call), id(l.put)))
        .collect();
    assert_eq!(
        got,
        vec![
            (100, Some(1), Some(2)),
            (200, Some(3), None),
            (300, None, Some(4)),
            // The put is beside the first call, which must not read "not listed".
            (400, Some(5), Some(7)),
            (400, Some(6), None),
        ]
    );
    assert!(lines_of(&[]).is_empty());
}

#[test]
fn test_group_html_prices_put_the_strike_in_the_middle() {
    let mut s = picture();
    s.groups[0].at_the_money_paise = Ok(2_400_000);
    let html = group_html(&s, &s.groups[0], &ban("nil", &[]), NOW);
    let lines = table_lines(&html, 0);
    assert_eq!(lines.len(), 2, "one line a strike");
    let (call, put) = lines[0]
        .split_once("<td class=\"strike\">24,000.00</td>")
        .expect("the strike in the middle");
    assert!(call.starts_with(" class=\"money\" id=\"price\">"));
    assert!(html.contains("<a href=\"#price\">") && html.contains("id=\"greek\""));
    // The call runs towards the strike, so the lot is next to it.
    assert!(
        call.ends_with(
            "<td>2 s ago</td><td>1,300</td><td>-650</td><td>12,34,500</td><td>12.3%</td>\
             <td>-</td><td>100.00</td><td>10 min ago</td><td>100.05</td><td>ATM</td><td>65</td>"
        ),
        "{call}"
    );
    // The put is old, has no lot, no price and no open interest: no zero.
    assert!(
        put.starts_with(
            "<td>-</td><td>ITM-2</td><td class=\"old\">-</td><td class=\"old\">-</td>\
             <td class=\"old\">-</td><td class=\"old\">-</td><td class=\"old\">-</td>\
             <td class=\"old\">none reported</td><td class=\"old\">-</td>\
             <td class=\"old\">-</td><td class=\"old\">48 s ago</td>"
        ),
        "{put}"
    );
    // A strike with one side, and that side not listened to.
    let (call, put) = lines[1].split_once("24,050.00</td>").expect("a strike");
    assert!(call.contains("colspan=\"9\">we do not listen to this one</td><td>-</td>"));
    assert!(call.contains("<td class=\"look\">65?</td>"));
    assert!(put.starts_with("<td class=\"none gap\" colspan=\"11\">not listed</td>"));
    assert!(html.contains("Volatility is missing on 1: 1 no recent trade"));
    assert!(html.contains("Change in open interest is missing on 1: 1 no number from the last"));
    assert!(html.contains("A lot size with a ?"));
    assert!(!html.contains("counted along"));
}

#[test]
fn test_every_line_of_both_tables_has_the_same_width() {
    let mut s = picture();
    // One more contract with no update yet.
    s.rows.push(blank_row(4, 2_410_000, OptionLeg::Pe));
    s.groups[0].rows = 0..4;
    let html = group_html(&s, &s.groups[0], &ban("nil", &[]), NOW);
    for (n, columns) in [(0, PRICE_COLUMNS.len()), (1, GREEK_COLUMNS.len())] {
        let lines = table_lines(&html, n);
        assert_eq!(lines.len(), 3);
        for line in lines {
            assert_eq!(width(line), 2 * columns + 1, "table {n}: {line}");
        }
    }
    assert!(html.contains("no update yet today"));
}

#[test]
fn test_group_html_greeks_show_numbers_or_the_reason() {
    let s = picture();
    let html = group_html(&s, &s.groups[0], &ban("nil", &[]), NOW);
    let line = table_lines(&html, 1)[0];
    let (call, put) = line.split_once("24,000.00</td>").expect("a strike");
    assert!(
        call.contains(
            "<td>0</td><td>1,300</td><td>650</td><td>2.00</td><td>12.35</td><td>-8.50</td>\
             <td>0.00123</td><td>0.501</td>"
        ),
        "{call}"
    );
    assert!(put.contains("colspan=\"5\">no recent trade and no buyer and seller price</td>"));
    assert!(put.contains("colspan=\"3\">not worked out yet</td>"));
    assert!(
        html.contains("last trade on 1 options, and from halfway between the bid and the ask on 0")
    );
    // A volatility that is not a number is a dash with no percent sign.
    let mut row = s.rows[0].clone();
    if let Ok(g) = &mut row.greeks {
        g.implied_volatility = f64::NAN;
        g.delta = f64::INFINITY;
    }
    let ages = Ages::of(&s, NOW);
    assert_eq!(price_cells(&row, &ages)[6], "<td>-</td>");
    assert_eq!(greek_cells(&row, &ages)[0], "<td>-</td>");
}

#[test]
fn test_group_html_says_why_there_is_no_spot_and_when_the_spot_is_of_another_day() {
    let mut s = picture();
    let html = group_html(&s, &s.groups[0], &ban("nil", &[]), NOW);
    assert!(html.contains("Price now: no price for the share or index yet"));
    assert!(html.contains("When they stop trading: we do not know when"));
    assert!(!html.contains("class=\"money\""));
    let g = &mut s.groups[0];
    g.spot_paise = Some(2_401_010);
    g.spot_trade_ist_secs = Some(NOW_SECS - 86_400);
    g.at_the_money_paise = Ok(2_400_000);
    g.ends_ist_secs = Ok(NOW_SECS);
    let html = group_html(&s, &s.groups[0], &ban("nil", &[]), NOW);
    assert!(html.contains("<b>24,010.10</b>, traded at 09:05:07 AM on 23 Dec 2026"));
    assert!(html.contains("stopped trading at 09:05:07 AM on 24 Dec 2026"));
    let earlier = group_html(&s, &s.groups[0], &ban("nil", &[]), NOW - NANOS_PER_SEC);
    assert!(earlier.contains("options stop trading at"));
}

#[test]
fn test_grey_is_judged_when_the_picture_was_made_not_when_it_is_read() {
    let mut s = picture();
    s.minute_ist_secs = NOW_SECS - 67;
    // Read 50 s later: the call was fresh in the picture, the put was not.
    let html = group_html(&s, &s.groups[0], &ban("nil", &[]), NOW + 50 * NANOS_PER_SEC);
    let line = table_lines(&html, 0)[0];
    assert!(line.contains("<td>52 s ago</td>"), "{line}");
    assert!(line.contains("<td class=\"old\">98 s ago</td>"), "{line}");
    assert!(html.contains("the minute that began at 09:04:00 AM"));
    // A picture nobody renews goes grey as a whole.
    let late = NOW + (PICTURE_OLD_AFTER_SECS + 1) * NANOS_PER_SEC;
    let html = group_html(&s, &s.groups[0], &ban("nil", &[]), late);
    let line = table_lines(&html, 0)[0];
    assert!(line.contains("<td class=\"old\">2 min ago</td>"), "{line}");
}

#[test]
fn test_heading_says_when_the_picture_is_of_an_earlier_day() {
    let s = picture();
    assert!(!heading(&s, NOW + 3_600 * NANOS_PER_SEC).contains("not from today"));
    let next = heading(&s, NOW + SECS_PER_DAY * NANOS_PER_SEC);
    assert!(next.contains("They are from 24 Dec 2026, not from today"));
}

#[test]
fn test_two_contracts_on_the_strike_at_the_money_give_one_link_target() {
    let mut s = picture();
    s.groups[0].at_the_money_paise = Ok(2_400_000);
    s.rows.insert(1, blank_row(9, 2_400_000, OptionLeg::Ce));
    s.groups[0].rows = 0..4;
    let html = group_html(&s, &s.groups[0], &ban("nil", &[]), NOW);
    assert_eq!(html.matches("id=\"price\"").count(), 1);
    assert_eq!(html.matches("<tr class=\"money\"").count(), 4);
}

#[test]
fn test_ban_html_never_reads_unknown_as_clear() {
    let s = picture();
    let share = &s.groups[0];
    assert!(ban_html(share, &ban("listed", &["M&M"])).contains("In today's F&amp;O ban: no new"));
    assert!(ban_html(share, &ban("listed", &["SAIL"])).contains("Not in today's"));
    assert!(ban_html(share, &ban("nil", &[])).contains("Not in today's"));
    for state in [
        "not_read",
        "missing",
        "waiting",
        "bad",
        "no_contracts",
        "unknown_names",
    ] {
        let html = ban_html(share, &ban(state, &[]));
        assert!(html.contains("We do not know"), "{state}");
        assert!(html.contains("ban &lt;text&gt;"));
    }
    // A list with a name nobody recognised still names the others.
    assert!(ban_html(share, &ban("unknown_names", &["M&M"])).contains("no new position"));
    // An index is never on it, even one with the same name.
    assert_eq!(ban_html(&s.groups[1], &ban("listed", &["NIFTY"])), "");
}

#[test]
fn test_list_html_escapes_names_and_marks_a_banned_one() {
    let mut s = picture();
    let html = list_html(&s, &ban("listed", &["M&M", "NIFTY"]), NOW);
    assert!(html.contains(
        "<a href=\"/chain/M%26M?expiry=20261229\">M&amp;M</a> <span class=\"look\">BAN</span></td>\
         <td>29 Dec 2026</td><td>-</td><td>-</td><td>-</td><td>2</td><td>3</td>"
    ));
    assert_eq!(html.matches("BAN</span>").count(), 1);
    assert!(!html.contains("0.00"), "unknown is never zero");
    assert!(!html.contains("These numbers are old"));
    assert!(!html.contains("did not reach"));
    s.packets_missed = 1_200;
    s.unplaced = 7;
    s.since_ist_ns = Some(NOW);
    let late = list_html(&s, &ban("nil", &[]), NOW + 121 * NANOS_PER_SEC);
    for part in [
        "nothing new for 2 min",
        "1,200 price updates did not reach",
        "7 options we listen to are not in",
        "Listening since 09:05:07 AM",
    ] {
        assert!(late.contains(part), "{part}");
    }
}

/// Everything of one name stopped together: its ratio stays, with its age, and
/// is never shown as the one of now.
#[test]
fn test_the_ratio_of_a_name_gone_quiet_is_grey_and_says_since_when() {
    let mut s = picture();
    s.minute_ist_secs = NOW_SECS - 67;
    s.groups[0].pcr = Pcr {
        put_open_interest: 300,
        call_open_interest: 200,
        puts: 1,
        calls: 1,
        puts_heard: 1,
        calls_heard: 1,
        newest_ist_ns: Some(NOW - 2 * NANOS_PER_SEC),
        ..Pcr::default()
    };
    let fresh = list_html(&s, &ban("nil", &[]), NOW);
    assert!(fresh.contains("<td>1.50</td>"));
    let page = |s: &ChainSnapshot| group_html(s, &s.groups[0], &ban("nil", &[]), NOW);
    assert!(!page(&s).contains("Nothing has come for these options"));
    s.groups[0].pcr.newest_ist_ns = Some(NOW - 1_200 * NANOS_PER_SEC);
    let old = list_html(&s, &ban("nil", &[]), NOW);
    assert!(old.contains("<td class=\"old\">1.50, 20 min old</td>"));
    assert!(page(&s).contains("Nothing has come for these options since 08:45:07 AM."));
    // Nothing was ever heard: a dash, and no made-up time.
    s.groups[0].pcr = Pcr::default();
    assert_eq!(ratio_cell(&s, &s.groups[0], NOW), "<td>-</td>");
    assert!(!page(&s).contains("Nothing has come for these options"));
}

#[test]
fn test_expiries_html_links_the_others_and_not_this_one() {
    let s = picture();
    let html = expiries_html(&s, &s.groups[1]);
    assert!(html.contains("<b>29 Dec 2026</b>"));
    assert!(html.contains("<a href=\"/chain/NIFTY?expiry=20270105\">05 Jan 2027</a>"));
    assert!(!html.contains("M%26M"));
}

#[test]
fn test_pcr_html_says_not_known_and_how_much_was_heard() {
    let html = pcr_html(&Pcr::default());
    assert_eq!(html.matches("<b>not known</b>").count(), 2);
    assert!(!html.contains("heard from"));
    let html = pcr_html(&Pcr {
        put_open_interest: 1_234_500,
        puts: 10,
        puts_heard: 9,
        puts_volume_known: 9,
        puts_listed: 12,
        calls: 8,
        calls_listed: 12,
        ..Pcr::default()
    });
    assert!(
        html.contains("heard from 9 of 10 puts and 0 of 8 calls: puts 12,34,500, calls not known")
    );
    assert!(html.contains("Traded today: puts 0, calls not known."));
    assert!(html.contains("since the last session: puts not known, calls not known."));
    assert!(html.contains("we heard 9 of 24."));
    assert!(!html.contains("Nothing new for over"));
}

#[test]
fn test_pcr_html_shows_what_was_added_and_what_went_quiet() {
    let both = Pcr {
        put_open_interest: 300,
        call_open_interest: 200,
        put_open_interest_change: 150,
        call_open_interest_change: 100,
        puts: 1,
        calls: 1,
        puts_heard: 1,
        calls_heard: 1,
        puts_change_known: 1,
        calls_change_known: 1,
        puts_quiet: 1,
        ..Pcr::default()
    };
    let html = pcr_html(&both);
    assert!(html.contains("puts +150, calls +100 (1.50 puts for each call)."));
    assert!(html.contains("Nothing new for over 3 minutes from 1 puts and 0 calls"));
    // Calls went down: the two sums, and no ratio.
    let fell = pcr_html(&Pcr {
        call_open_interest_change: -100,
        ..both
    });
    assert!(fell.contains("puts +150, calls -100."));
}

#[test]
fn test_greek_cells_show_a_dash_when_no_side_is_known_and_link_to_the_day() {
    let mut s = picture();
    let ages = Ages::of(&s, NOW);
    s.rows[0].contract = Arc::from("M&M-29Dec2026-3000-CE");
    s.rows[0].flow = Ok(FlowMinute {
        buyer: 0,
        seller: 0,
        not_known: 1_300,
    });
    let cells = greek_cells(&s.rows[0], &ages);
    assert_eq!(cells.len(), GREEK_COLUMNS.len());
    assert_eq!(cells[5..8], ["<td>-</td>", "<td>-</td>", "<td>1,300</td>"]);
    assert_eq!(
        cells[8],
        "<td><a href=\"/flow/M%26M-29Dec2026-3000-CE\">see</a></td>"
    );
    // Heard, and nothing traded in the minute: a real 0.
    s.rows[0].flow = Ok(FlowMinute::default());
    assert_eq!(greek_cells(&s.rows[0], &ages)[5], "<td>0</td>");
}

#[test]
fn test_day_line_leaves_a_gap_and_needs_two_minutes() {
    let point = |minute: i64, by_open_interest| DayPoint {
        minute_ist_secs: NOW_SECS + minute * 60,
        by_open_interest,
        by_volume: None,
    };
    assert_eq!(day_line(&[]), "");
    assert_eq!(day_line(&[point(0, Some(1.0)), point(1, None)]), "");
    let html = day_line(&[
        point(0, Some(1.0)),
        point(1, Some(1.5)),
        point(2, Some(f64::NAN)),
        point(4, Some(0.5)),
    ]);
    assert!(
        html.contains("d=\"M0.0 60.0h0L150.0 0.0M600.0 120.0h0\""),
        "{html}"
    );
    assert!(html.contains("lowest 0.50, highest 1.50, last 0.50\""));
    // Minutes with no point at all (nothing arrived) are a gap too.
    let silent = day_line(&[point(0, Some(1.0)), point(20, Some(2.0))]);
    assert!(silent.contains("M0.0 120.0h0M600.0 0.0h0"), "{silent}");
    // The same number all day sits in the middle, not off the drawing.
    let flat = day_line(&[point(0, Some(0.9)), point(1, Some(0.9))]);
    assert!(flat.contains("M0.0 60.0h0L600.0 60.0"));
}

#[test]
fn test_drawn_pages_are_kept_for_seconds_only_and_never_grow() {
    let pages = DrawnPages::new_at(0);
    let start = Instant::now();
    let page = |name: &str, expiry_ymd, drawn, body: &str| DrawnPage {
        name: Arc::from(name),
        expiry_ymd,
        drawn,
        body: Arc::from(body),
    };
    pages.put_at(page("NIFTY", 1, start, "a"), 0);
    pages.put_at(page("NIFTY", 2, start, "b"), 0);
    assert_eq!(pages.get_at("NIFTY", 1, start, 0).as_deref(), Some("a"));
    assert_eq!(pages.get_at("NIFTY", 2, start, 0).as_deref(), Some("b"));
    assert!(pages.get_at("NIFTY", 3, start, 0).is_none());
    assert!(pages.get_at("TCS", 1, start, 0).is_none());
    assert!(pages.get_at("NIFTY", 1, start + PAGE_KEPT_FOR, 0).is_none());
    pages.put_at(page("NIFTY", 1, start, "c"), 0);
    assert_eq!(pages.get_at("NIFTY", 1, start, 0).as_deref(), Some("c"));
    for n in 10..200 {
        pages.put_at(page("X", n, start, ""), 0);
    }
    assert_eq!(pages.inner.lock().expect("lock").pages.len(), PAGES_KEPT);
    pages.put_at(page("Y", 1, start + PAGE_KEPT_FOR, ""), 0);
    assert_eq!(pages.inner.lock().expect("lock").pages.len(), 1);
}

/// Asks through real routes, so the name and the expiry come out of a link.
async fn ask(link: &str) -> (StatusCode, String) {
    use tower::ServiceExt;
    let router = axum::Router::new()
        .route("/chain", axum::routing::get(chain_list))
        .route("/chain/{name}", axum::routing::get(chain_of))
        .route("/flow", axum::routing::get(flow_list))
        .route("/flow/{contract}", axum::routing::get(flow_of));
    let request = axum::http::Request::builder()
        .uri(link)
        .body(axum::body::Body::empty())
        .expect("a request");
    let response = router.oneshot(request).await.expect("an answer");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("a page");
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn test_chain_list_and_chain_of_serve_the_published_picture() {
    let s = picture();
    let links: Vec<String> = s.groups.iter().map(link_of).collect();
    publish_option_chain(Arc::new(s));
    let (status, html) = ask("/chain").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(&links[0]));
    // With its expiry, and the nearest one without.
    for link in [links[0].as_str(), "/chain/M%26M"] {
        let (status, html) = ask(link).await;
        assert_eq!(status, StatusCode::OK, "{link}");
        assert!(html.contains("<h1>M&amp;M 29 Dec 2026</h1>"));
        assert!(html.contains("we do not listen to this one"));
        // No ban record in a test folder: unknown, never clear.
        assert!(html.contains("We do not know if it is in today"));
        assert!(!html.contains("script"));
    }
    let (_, html) = ask(&links[2]).await;
    assert!(html.contains("<b>05 Jan 2027</b>"));
    for link in [
        "/chain/%3Cb%3E",
        "/chain/NIFTY?expiry=20270106",
        "/chain/NIFTY?expiry=soon",
        "/chain/NIFTY?expiry=",
    ] {
        let (status, html) = ask(link).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{link}");
        assert!(!html.contains("<b>"));
    }
    // The pages of who started the trades read the same picture.
    let (status, html) = ask("/flow").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("<h2>Busiest options today</h2>"), "{html}");
    let (status, html) = ask("/flow/TEST-2400000-CE").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("<h1>TEST-2400000-CE</h1>") && html.contains("<svg"));
    let (_, html) = ask("/flow/TEST-2400000-PE").await;
    assert!(html.contains("<p>Put at 24,000.00."), "{html}");
    let (status, _) = ask("/flow/TEST-1-CE").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// The sentences a page shows only now and then.
#[test]
fn test_group_html_explains_an_uneven_list_and_a_price_with_no_time() {
    let mut s = picture();
    s.groups[0].spot_paise = Some(2_400_050);
    s.rows[0].differs_from_grid = true;
    s.rows[0].open_interest = OpenInterest::NotHeard;
    let html = group_html(&s, &s.groups[0], &ban("nil", &[]), NOW);
    assert!(html.contains("<p>Price now <b>24,000.50</b>. "));
    assert!(html.contains("they are not evenly spaced here."));
    assert!(!html.contains("12,34,500"));
}
