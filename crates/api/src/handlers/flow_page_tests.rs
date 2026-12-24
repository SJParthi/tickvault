#![cfg(test)]
//! Tests of [`super`].

use std::sync::Arc;

use tickvault_common::option_chain::flow::FlowMinute;
use tickvault_common::option_chain::flow::day::MAX_KEPT;
use tickvault_common::option_chain::pcr::Pcr;
use tickvault_common::option_chain::{ChainGroup, Unknown, blank_row};

use super::*;

/// 24 Dec 2026, 09:15 IST.
const OPEN: i64 = 1_798_103_700;

fn row(id: u64, name: &str, day_volume: u32) -> ChainRow {
    let mut r = blank_row(id, 2_400_000, OptionLeg::Ce);
    r.contract = Arc::from(name);
    r.lot = Some(65);
    r.day_volume = Some(day_volume);
    r.last_paise = Some(10_005);
    r
}

/// The picture of `minute` minutes after the open. `flow` is for every row.
fn picture(minute: i64, flow: (u32, u32, u32), last_paise: i64) -> ChainSnapshot {
    let mut rows = vec![
        row(1, "M&M-29Dec2026-3500-CE", 650),
        row(2, "NIFTY-29Dec2026-24000-CE", 65_000),
        row(3, "NIFTY-29Dec2026-24050-CE", 6_500),
    ];
    rows[1].steps_from_money = Some(0);
    rows[2].steps_from_money = Some(1);
    for r in &mut rows {
        r.last_paise = Some(last_paise);
        r.flow = Ok(FlowMinute {
            buyer: flow.0,
            seller: flow.1,
            not_known: flow.2,
        });
    }
    let group = |name: &str, kind, expiry_ymd, rows| ChainGroup {
        underlying: Arc::from(name),
        underlying_key: None,
        option_segment: 2,
        kind,
        expiry_ymd,
        ends_ist_secs: Err(Unknown::NoClosingTime),
        spot_paise: None,
        spot_trade_ist_secs: None,
        at_the_money_paise: Err(Unknown::NoSpot),
        strikes_listed: 0,
        contracts_listed: 0,
        contracts_watched: 0,
        pcr: Pcr::default(),
        history: Arc::from([]),
        rows,
    };
    ChainSnapshot {
        minute_ist_secs: OPEN + minute * 60,
        built_ist_ns: (OPEN + minute * 60 + 62) * NANOS_PER_SEC,
        since_ist_ns: None,
        packets_missed: 0,
        unplaced: 0,
        old_after_secs: 5,
        groups: vec![
            group("NIFTY", DerivativeKind::Index, 20_261_229, 1..3),
            // A later expiry of the same index is not the one to offer.
            group("NIFTY", DerivativeKind::Index, 20_270_105, 0..0),
            group("M&M", DerivativeKind::Stock, 20_261_229, 0..1),
        ],
        rows,
    }
}

fn day_of(minutes: &[ChainSnapshot]) -> FlowDay {
    minutes
        .iter()
        .fold(FlowDay::default(), |d, p| d.with(p, MAX_KEPT))
}

#[test]
fn test_list_html_offers_the_index_at_the_money_then_the_busiest() {
    let s = picture(0, (65, 130, 4_805), 10_005);
    let html = list_html(&s, &day_of(std::slice::from_ref(&s)), s.built_ist_ns);
    let (money, busy) = html.split_once("Busiest options today").expect("two lists");
    assert_eq!(money.matches("<a href=\"/flow/").count(), 1);
    assert!(money.contains("/flow/NIFTY-29Dec2026-24000-CE\""));
    let at = |name: &str| busy.find(name).expect("listed");
    assert!(at("24000-CE") < at("24050-CE") && at("24050-CE") < at("3500-CE"));
    assert!(busy.contains("<a href=\"/flow/M%26M-29Dec2026-3500-CE\">M&amp;M-29Dec2026-3500-CE"));
    assert!(money.contains("3.9 of every 100 shares"));
    assert!(busy.contains("<td>65</td><td>130</td><td>-65</td>"));
    assert!(html.contains("since 09:15 AM"));
    assert!(!html.contains("more than 2 minutes"));
    assert!(!html.contains("script"));
}

#[test]
fn test_list_html_with_nothing_counted_shows_dashes_not_zeros() {
    let mut s = picture(0, (0, 0, 0), 10_005);
    let late = s.built_ist_ns + 121 * NANOS_PER_SEC;
    let html = list_html(&s, &day_of(std::slice::from_ref(&s)), late);
    assert!(html.contains("<td>-</td><td>-</td><td>-</td><td>nothing counted yet</td>"));
    assert!(html.contains("more than 2 minutes"));
    for r in &mut s.rows {
        r.lot = None;
        r.steps_from_money = None;
    }
    let html = list_html(&s, &FlowDay::default(), late);
    assert_eq!(html.matches("None yet today.").count(), 2);
    assert!(html.contains("Counting not started yet"));
}

#[test]
fn test_contract_html_draws_every_minute_and_says_what_is_not_known() {
    let minutes = [
        picture(0, (65, 0, 6_435), 10_005),
        picture(1, (0, 0, 0), 10_005),
        picture(2, (0, 195, 0), 9_990),
    ];
    let day = day_of(&minutes);
    let s = &minutes[2];
    let html = contract_html(s, &s.rows[1], &day, s.built_ist_ns);
    for part in [
        "Call at 24,000.00. Last price <span class=\"\">99.90</span>.",
        "<td>Shares started by buyers</td><td>65</td>",
        "<td>Shares started by sellers</td><td>195</td>",
        "<td>Difference</td><td>-130</td>",
        "<td>Not known</td><td>6,435</td>",
        "<td>Side known for</td><td>3.8 of every 100 shares</td>",
        "<title>09:15 AM: price 100.05, buyers 65, sellers 0, not known 6,435, running +65</title>",
        "<title>09:17 AM: price 99.90, buyers 0, sellers 195, not known 0, running -130</title>",
        "We never guess them",
    ] {
        assert!(html.contains(part), "{part}: {html}");
    }
    assert_eq!(html.matches("<title>").count(), 2, "no trade, no numbers");
    assert!(!html.contains("NaN") && !html.contains("inf"));
    assert!(!html.contains("script"));
}

/// A minute of trades between the two prices: nobody can say who started them,
/// so the counts are dashes, on every place that shows them.
#[test]
fn test_counts_with_no_known_side_are_dashes_not_zeros() {
    let s = picture(0, (0, 0, 6_500), 10_005);
    let day = day_of(std::slice::from_ref(&s));
    let list = list_html(&s, &day, s.built_ist_ns);
    assert!(list.contains("<td>-</td><td>-</td><td>-</td><td>none of the shares</td>"));
    let html = contract_html(&s, &s.rows[1], &day, s.built_ist_ns);
    for part in [
        "<td>Shares started by buyers</td><td>-</td>",
        "<td>Difference</td><td>-</td>",
        "<td>Not known</td><td>6,500</td>",
        "buyers -, sellers -, not known 6,500",
        "not known 6,500, running -",
        "<td>-</td><td>-</td><td>6,500</td><td>-</td></tr>",
    ] {
        assert!(html.contains(part), "{part}: {html}");
    }
    // One side known: the other one is a real 0.
    let t = |buyer, seller, not_known| FlowTotal {
        buyer,
        seller,
        not_known,
    };
    assert_eq!(known_sides(t(0, 65, 9)), ["0", "65", "-65"]);
    assert_eq!(known_sides(t(65, 65, 0)), ["65", "65", "0"]);
    assert!(known_sides(t(u64::MAX, 1, 0))[2].starts_with("+92,23,"));
    assert_eq!(
        known_part(t(65, 0, 100_000)),
        "under 0.1 of every 100 shares"
    );
    assert_eq!(known_part(t(1, 0, 0)), "100.0 of every 100 shares");
}

#[test]
fn test_list_html_says_when_minutes_were_left_out_and_shows_no_volume_as_a_dash() {
    let mut s = picture(0, (65, 0, 0), 10_005);
    let full = FlowDay::default().with(&s, 0);
    assert!(full.is_full());
    s.rows[1].day_volume = None;
    let html = list_html(&s, &full, s.built_ist_ns);
    assert!(html.contains("Later minutes are missing."));
    assert!(
        html.contains("<td class=\"\">100.05</td><td>-</td>"),
        "{html}"
    );
}

/// The picture is made once a minute, so an option is not called quiet only
/// because the page is read 50 seconds later.
#[test]
fn test_last_price_is_grey_with_its_age_when_the_option_had_gone_quiet() {
    let mut s = picture(0, (0, 0, 0), 10_005);
    let built = s.built_ist_ns;
    let mut read = |ago_secs: i64, later_secs: i64| {
        s.rows[0].updated_ist_ns = Some(built - ago_secs * NANOS_PER_SEC);
        last_price(&s, &s.rows[0], built + later_secs * NANOS_PER_SEC)
    };
    assert_eq!(read(5, 50), ("", "100.05".to_owned()));
    assert_eq!(read(6, 50), ("old", "100.05, 56 s old".to_owned()));
    // The picture itself is old, so everything in it is.
    assert_eq!(read(0, 121), ("old", "100.05, 2 min old".to_owned()));
    assert_eq!(read(0, 7_200), ("old", "100.05, 2 h old".to_owned()));
    s.rows[0].updated_ist_ns = Some(built - 48 * NANOS_PER_SEC);
    let html = list_html(&s, &FlowDay::default(), built);
    assert!(html.contains("<td class=\"old\">100.05, 48 s old</td>"));
    s.rows[0].last_paise = None;
    assert_eq!(last_price(&s, &s.rows[0], built), ("", "-".to_owned()));
}

/// The first of two contracts of one name is not listened to; the second has
/// the trades. Neither hides the other.
#[test]
fn test_contracts_html_shows_both_contracts_of_one_name() {
    let mut s = picture(0, (65, 0, 0), 10_005);
    let name = Arc::clone(&s.rows[1].contract);
    s.rows[0].contract = Arc::clone(&name);
    s.rows[0].watched = false;
    s.rows[0].flow = Err(Unknown::NotWatched);
    let day = day_of(std::slice::from_ref(&s));
    let html = contracts_html(&s, &name, &day, s.built_ist_ns).expect("listed");
    assert!(html.contains("We do not listen to this option"));
    assert_eq!(html.matches("<svg").count(), 1);
    assert!(html.contains("<td>Shares started by buyers</td><td>65</td>"));
    assert!(contracts_html(&s, "NIFTY", &day, s.built_ist_ns).is_none());
}

#[test]
fn test_contract_html_says_why_there_is_no_drawing() {
    let s = picture(0, (0, 0, 0), 10_005);
    let day = day_of(std::slice::from_ref(&s));
    let mut r = s.rows[0].clone();
    let html = contract_html(&s, &r, &day, s.built_ist_ns);
    assert!(html.contains("No trade has been counted for this option yet."));
    assert!(!html.contains("<svg"));
    r.watched = false;
    let html = contract_html(&s, &r, &day, s.built_ist_ns);
    assert!(html.contains("We do not listen to this option"));
}

/// Every place on the paper is inside it, whatever the numbers.
#[test]
fn test_the_drawing_stays_on_the_paper() {
    let point = |minute: i64, last_paise, buyer, seller, running| FlowPoint {
        minute_ist_secs: OPEN + minute * 60,
        last_paise,
        flow: FlowMinute {
            buyer,
            seller,
            not_known: 0,
        },
        running: Some(running),
    };
    let big = u32::MAX;
    let lines = [
        vec![point(0, None, 1, 0, 1)],
        vec![point(0, Some(5), 0, 0, 0)],
        vec![
            point(0, Some(1), big, 0, i64::from(big)),
            point(1_439, Some(i64::from(big)), 0, big, 0),
        ],
        (0..375)
            .map(|m| point(m, Some(100 + m), 65, 130, -65 * (m + 1)))
            .collect(),
    ];
    for line in lines {
        let until = line.last().expect("one").minute_ist_secs;
        let svg = chart::svg(&line, OPEN, until);
        for (key, most) in [(" x=\"", 900.0), (" y=\"", 584.0)] {
            for part in svg.split(key).skip(1) {
                let at: f64 = part
                    .split('"')
                    .next()
                    .expect("quoted")
                    .parse()
                    .expect("a number");
                assert!((0.0..=most).contains(&at), "{key}{at}");
            }
        }
        for d in svg.split(" d=\"").skip(1) {
            let d = d.split('"').next().expect("quoted");
            for n in d.split(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-')) {
                let n: f64 = if n.is_empty() {
                    continue;
                } else {
                    n.parse().expect("a number")
                };
                assert!((0.0..=900.0).contains(&n), "{n} in {d}");
            }
        }
    }
}

#[test]
fn test_grouped_signed_and_rupees_read_the_indian_way() {
    let words = |n| grouped(n);
    assert_eq!(words(0), "0");
    assert_eq!(words(999), "999");
    assert_eq!(words(1_000), "1,000");
    assert_eq!(words(1_234_567), "12,34,567");
    assert_eq!(words(123_456_789), "12,34,56,789");
    assert_eq!(
        (signed(5), signed(-1_500), signed(0)),
        ("+5".into(), "-1,500".into(), "0".into())
    );
    assert_eq!(rupees(Some(5)), "0.05");
    assert_eq!(rupees(Some(2_400_050)), "24,000.50");
    assert_eq!(rupees(None), "-");
    assert_eq!(minute_clock(OPEN), "09:15 AM");
    assert_eq!(minute_clock(OPEN + 6 * 3_600), "03:15 PM");
}
