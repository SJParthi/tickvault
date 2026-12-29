//! `GET /chain` and `GET /chain/{name}?expiry=YYYYMMDD`: the live option chain.
//!
//! The first page lists every share and index we listen to, one line an
//! expiry. The second is one whole chain: every listed strike in the middle,
//! the call on the left and the put on the right, first the prices and then
//! the Greeks and who started the trades. Written wholly in Rust, no script.
//!
//! # Not knowing
//!
//! A number that is not known is a dash or its reason in words, never 0. A
//! strike the exchange lists for one side only says "not listed" on the other,
//! and two contracts on one strike and side get a line each.
//!
//! # Cost
//!
//! It reads the one picture in memory and the day's small ban file, never the
//! database. A page is O(rows of one name) to draw, on the blocking pool, and
//! is kept for [`PAGE_KEPT_FOR`]. Rate limited in `lib.rs` with a budget of its
//! own.

use std::path::Path as FilePath;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use axum::extract::{Path, Query};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;

use tickvault_common::contract_clock::DerivativeKind;
use tickvault_common::moneyness::OptionLeg;
use tickvault_common::option_chain::greeks::PriceFrom;
use tickvault_common::option_chain::pcr::{DayPoint, Pcr, QUIET_AFTER_SECS};
use tickvault_common::option_chain::{
    ChainGroup, ChainRow, ChainSnapshot, OpenInterest, Unknown, latest_option_chain_with_day,
};

use super::fno_ban::{FnoBanView, load_ban_view};
use super::fno_stocks::FNO_UNDERLYING_ARTIFACT_DIR;
use super::plain_page::{
    PICTURE_OLD_AFTER_SECS, age, escape_html, grouped, ist_clock, ist_date, now_ist_ns, path_part,
    plain_page, rupees, signed,
};

const REFRESH_SECS: u32 = 30;
const NANOS_PER_SEC: i64 = 1_000_000_000;
const SECS_PER_DAY: i64 = 86_400;
const SECS_PER_MINUTE: i64 = 60;
const NONE_YET: &str = "<p>No option chain yet. It fills a minute after the live prices \
     start. On a holiday, or when it is switched off, it stays empty.</p>";

/// The strike stays in view while the table is moved sideways on a phone.
const STYLE: &str = "<style>.wide{overflow-x:auto}.wide td,.wide th{text-align:right}\
     .strike{position:sticky;left:0;right:0;background:#eef2f7;font-weight:bold}\
     .money .strike{background:#ffe08a}.wide .gap{text-align:center}\
     .wide .old,.wide .none{color:#666}</style>";

/// Columns of the first table from the strike outwards; the call side is the
/// same, mirrored.
const PRICE_COLUMNS: [&str; 11] = [
    "Lot",
    "From the money",
    "Price",
    "Last trade",
    "Bid",
    "Ask",
    "Volatility",
    "Open interest",
    "Change in it",
    "Traded today",
    "Updated",
];
/// Lot and distance from the money are known without any price.
const COLUMNS_WITHOUT_A_PRICE: usize = 2;

/// Columns of the second table: five Greeks, who started the trades, and the
/// way to the day's drawing of them.
const GREEK_COLUMNS: [&str; 9] = [
    "Delta",
    "Gamma",
    "Theta a day",
    "Vega",
    "Rho",
    "By buyers",
    "By sellers",
    "Not known",
    "All day",
];
const GREEKS_ALONE: usize = 5;
const SIDES_ALONE: usize = 3;

fn whole(n: Option<u32>) -> String {
    n.map_or_else(|| "-".to_owned(), |n| grouped(u64::from(n)))
}

/// A worked-out number, or a dash when it is not a number. One that rounds to
/// nothing has no sign: `0.00`, never `-0.00`.
fn fixed(x: f64, places: usize) -> String {
    if !x.is_finite() {
        return "-".to_owned();
    }
    let text = format!("{x:.places$}");
    match text.strip_prefix('-') {
        Some(size) if size.bytes().all(|b| matches!(b, b'0' | b'.')) => size.to_owned(),
        _ => text,
    }
}

/// `29 Dec 2026` of `20261229`.
fn expiry_text(ymd: u32) -> String {
    i32::try_from(ymd / 10_000)
        .ok()
        .and_then(|y| chrono::NaiveDate::from_ymd_opt(y, ymd / 100 % 100, ymd % 100))
        .map_or_else(|| ymd.to_string(), |d| d.format("%d %b %Y").to_string())
}

/// `10:42:01 AM`, with the date when it is not the picture's day.
fn when(ist_secs: i64, s: &ChainSnapshot) -> String {
    let day = |secs: i64| secs.div_euclid(SECS_PER_DAY);
    if day(ist_secs) == day(s.built_ist_ns.div_euclid(NANOS_PER_SEC)) {
        ist_clock(ist_secs)
    } else {
        format!("{} on {}", ist_clock(ist_secs), ist_date(ist_secs))
    }
}

/// `ITM-2`, `ATM`, `OTM+5` or a dash (brutex's own spelling). A star marks a
/// count that the fixed grid would give differently.
fn steps(row: &ChainRow) -> String {
    let star = if row.differs_from_grid { "*" } else { "" };
    match row.steps_from_money {
        None => "-".to_owned(),
        Some(0) => format!("ATM{star}"),
        Some(n) if n < 0 => format!("ITM-{}{star}", n.unsigned_abs()),
        Some(n) => format!("OTM+{n}{star}"),
    }
}

/// When the picture was made, since when we listen, and what is wrong with it.
fn heading(s: &ChainSnapshot, now_ist_ns: i64) -> String {
    let made = s.built_ist_ns.div_euclid(NANOS_PER_SEC);
    let old = now_ist_ns.saturating_sub(s.built_ist_ns) / NANOS_PER_SEC;
    let mut out = format!("<p>Made at {} on {}.", ist_clock(made), ist_date(made));
    if let Some(since) = s.since_ist_ns {
        out.push_str(&format!(
            " Listening since {}.",
            ist_clock(since.div_euclid(NANOS_PER_SEC))
        ));
    }
    out.push_str("</p>");
    if old > PICTURE_OLD_AFTER_SECS {
        out.push_str(&format!(
            "<p class=\"look\">These numbers are old: nothing new for {}. That is normal when \
             the market is closed. In market hours it means the live prices stopped.</p>",
            age(old)
        ));
    }
    if made.div_euclid(SECS_PER_DAY) < now_ist_ns.div_euclid(NANOS_PER_SEC * SECS_PER_DAY) {
        out.push_str(&format!(
            "<p class=\"look\">They are from {}, not from today. Where a number below says today, \
             it means that day.</p>",
            ist_date(made)
        ));
    }
    if s.packets_missed > 0 {
        out.push_str(&format!(
            "<p class=\"look\">{} price updates did not reach this page since the app started. \
             The saved prices are not touched by that.</p>",
            grouped(s.packets_missed)
        ));
    }
    out
}

fn is_nse_fno_stock(g: &ChainGroup, row_segment: Option<u8>) -> bool {
    g.kind == DerivativeKind::Stock
        && row_segment.unwrap_or(g.option_segment)
            == tickvault_common::constants::EXCHANGE_SEGMENT_NSE_FNO
}

fn is_banned(s: &ChainSnapshot, g: &ChainGroup, ban: &FnoBanView) -> bool {
    is_nse_fno_stock(g, s.rows_of(g).first().map(|r| r.segment))
        && ban.banned.iter().any(|name| **name == *g.underlying)
}

/// The ban line of one name. The list holds NSE F&O shares only, so an index
/// or a non-NSE-F&O group (such as `EXCHANGE_SEGMENT_MCX_COMM`) has none.
fn ban_html_with_segment(g: &ChainGroup, row_segment: Option<u8>, ban: &FnoBanView) -> String {
    if !is_nse_fno_stock(g, row_segment) {
        String::new()
    } else if ban.banned.iter().any(|name| **name == *g.underlying) {
        "<p class=\"look\">In today's F&amp;O ban: no new position may be opened in it today.</p>"
            .to_owned()
    } else if matches!(ban.state.as_str(), "listed" | "nil") {
        "<p>Not in today's F&amp;O ban.</p>".to_owned()
    } else {
        format!(
            "<p class=\"none\">We do not know if it is in today's F&amp;O ban. {}</p>",
            escape_html(&ban.text)
        )
    }
}

fn ratio(x: Option<f64>) -> String {
    x.map_or_else(|| "not known".to_owned(), |x| fixed(x, 2))
}

/// One side's total, or that it is not known: silence is never read as 0.
fn total(shares: Option<u64>) -> String {
    shares.map_or_else(|| "not known".to_owned(), grouped)
}

fn change(shares: Option<i64>) -> String {
    shares.map_or_else(|| "not known".to_owned(), signed)
}

/// When the name's newest packet came, if the whole name had gone quiet as the
/// picture was made: its totals are then of that time, not of now.
fn quiet_since(s: &ChainSnapshot, g: &ChainGroup) -> Option<i64> {
    g.pcr
        .newest_ist_ns
        .filter(|_| g.pcr.is_quiet_at(s.minute_ist_secs))
}

/// The list's put/call cell; grey and with its age when the name went quiet.
fn ratio_cell(s: &ChainSnapshot, g: &ChainGroup, now_ist_ns: i64) -> String {
    let Some(x) = g.pcr.by_open_interest() else {
        return cell("", "-");
    };
    let x = fixed(x, 2);
    match quiet_since(s, g) {
        Some(at) => {
            let secs = now_ist_ns.saturating_sub(at) / NANOS_PER_SEC;
            cell("old", &format!("{x}, {} old", age(secs)))
        }
        None => cell("", &x),
    }
}

fn pcr_html(p: &Pcr) -> String {
    let mut out = format!(
        "<h2>Puts against calls (PCR)</h2><p>By open interest: <b>{}</b>. By shares traded today: \
         <b>{}</b>.",
        ratio(p.by_open_interest()),
        ratio(p.by_volume())
    );
    if p.puts_heard > 0 || p.calls_heard > 0 {
        let (calls, puts) = p.open_interest();
        let (calls_traded, puts_traded) = p.volume();
        let (calls_added, puts_added) = p.open_interest_change();
        let (heard, listed) = p.coverage();
        out.push_str(&format!(
            " Open interest heard from {} of {} puts and {} of {} calls: puts {}, calls {}. \
             Traded today: puts {}, calls {}. Open interest added since the last session: puts \
             {}, calls {}",
            p.puts_heard,
            p.puts,
            p.calls_heard,
            p.calls,
            total(puts),
            total(calls),
            total(puts_traded),
            total(calls_traded),
            change(puts_added),
            change(calls_added)
        ));
        if let Some(added) = p.by_open_interest_change() {
            out.push_str(&format!(" ({} puts for each call)", fixed(added, 2)));
        }
        out.push_str(&format!(
            ". Of every option the exchange lists here we heard {heard} of {listed}."
        ));
    }
    if p.puts_quiet > 0 || p.calls_quiet > 0 {
        out.push_str(&format!(
            " Nothing new for over {} minutes from {} puts and {} calls; their last numbers are \
             still counted.",
            QUIET_AFTER_SECS / SECS_PER_MINUTE,
            p.puts_quiet,
            p.calls_quiet
        ));
    }
    out.push_str("</p>");
    out
}

/// The day's put/call line by open interest, or nothing with fewer than two
/// points. A minute with no number, or with no point at all (nothing arrived),
/// is a gap, never a straight line across.
fn day_line(history: &[DayPoint]) -> String {
    const WIDTH: f64 = 600.0;
    const HEIGHT: f64 = 120.0;
    let known = |p: &DayPoint| {
        p.by_open_interest
            .filter(|v| v.is_finite())
            .map(|v| (p.minute_ist_secs, v))
    };
    let points: Vec<(i64, f64)> = history.iter().filter_map(known).collect();
    let (Some(first), Some(last)) = (points.first(), points.last()) else {
        return String::new();
    };
    if last.0 <= first.0 {
        return String::new();
    }
    let low = points.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
    let high = points.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
    let minutes = |a: i64, b: i64| {
        u32::try_from(b.saturating_sub(a) / SECS_PER_MINUTE).map_or(0.0, f64::from)
    };
    let span = minutes(first.0, last.0).max(1.0);
    let mut path = String::new();
    let mut before = None;
    for p in history {
        let Some((at, value)) = known(p) else {
            before = None;
            continue;
        };
        let x = minutes(first.0, at) / span * WIDTH;
        let y = if high > low {
            (high - value) / (high - low) * HEIGHT
        } else {
            HEIGHT / 2.0
        };
        // `h0` draws a dot when the minute stands alone.
        path.push_str(
            &if before.is_some_and(|b| at.saturating_sub(b) <= SECS_PER_MINUTE) {
                format!("L{x:.1} {y:.1}")
            } else {
                format!("M{x:.1} {y:.1}h0")
            },
        );
        before = Some(at);
    }
    let (from, to) = (ist_clock(first.0), ist_clock(last.0));
    format!(
        "<svg role=\"img\" viewBox=\"-4 -20 680 160\" width=\"680\" \
         style=\"max-width:100%;height:auto\" font-size=\"13\" fill=\"#555\" \
         aria-label=\"Puts for each call by open interest, {from} to {to}: lowest {low:.2}, \
         highest {high:.2}, last {end:.2}\">\
         <path d=\"M0 0H600M0 120H600\" stroke=\"#ddd\"/>\
         <path d=\"{path}\" fill=\"none\" stroke=\"#2a6fbb\" stroke-width=\"2\" \
         stroke-linecap=\"round\" stroke-linejoin=\"round\"/>\
         <text x=\"0\" y=\"-6\">highest {high:.2}</text><text x=\"0\" y=\"136\">{from}</text>\
         <text x=\"300\" y=\"136\" text-anchor=\"middle\">lowest {low:.2}</text>\
         <text x=\"600\" y=\"136\" text-anchor=\"end\">{to}</text>\
         <text x=\"600\" y=\"-6\" text-anchor=\"end\">last {end:.2}</text></svg>",
        end = last.1,
    )
}

fn list_html(s: &ChainSnapshot, ban: &FnoBanView, now_ist_ns: i64) -> String {
    let mut out = heading(s, now_ist_ns);
    out.push_str(&format!("<p>{}</p>", escape_html(&ban.text)));
    if s.unplaced > 0 {
        out.push_str(&format!(
            "<p class=\"look\">{} options we listen to are not in today's contract file, so they \
             are not shown.</p>",
            s.unplaced
        ));
    }
    out.push_str(
        "<p>Touch a name to see its whole chain. <a href=\"/flow\">Who started the trades</a> | \
         <a href=\"/premarket\">Morning check</a></p><div style=\"overflow-x:auto\"><table><tr><th>Name</th>\
         <th>Last day</th><th>Price now</th><th>Strike at the money</th><th>Puts / calls</th>\
         <th>Options listened to</th><th>Options listed</th></tr>",
    );
    for g in &s.groups {
        out.push_str(&format!(
            "<tr><td><a href=\"{}\">{}</a>{}</td><td>{}</td><td>{}</td><td>{}</td>{}\
             <td>{}</td><td>{}</td></tr>",
            link_of(g),
            escape_html(&g.underlying),
            if is_banned(s, g, ban) {
                " <span class=\"look\">BAN</span>"
            } else {
                ""
            },
            expiry_text(g.expiry_ymd),
            rupees(g.spot_paise),
            rupees(g.at_the_money_paise.ok()),
            ratio_cell(s, g, now_ist_ns),
            g.contracts_watched,
            g.contracts_listed,
        ));
    }
    out.push_str("</table></div>");
    out
}

fn link_of(g: &ChainGroup) -> String {
    format!(
        "/chain/{}?expiry={}",
        path_part(&g.underlying),
        g.expiry_ymd
    )
}

/// One table line: a strike with its call and its put.
struct Line<'a> {
    strike_paise: i64,
    call: Option<&'a ChainRow>,
    put: Option<&'a ChainRow>,
}

/// The rows as lines, in the order they come (lowest strike first). A second
/// contract on the same strike and side opens a line of its own, so none is
/// lost, and each put goes on the first line of its strike with room. O(rows)
/// when no strike is listed twice.
fn lines_of(rows: &[ChainRow]) -> Vec<Line<'_>> {
    let mut lines: Vec<Line<'_>> = Vec::with_capacity(rows.len() / 2 + 1);
    for row in rows {
        let is_same = |l: &&Line<'_>| l.strike_paise == row.strike_paise;
        let same = lines.iter().rev().take_while(is_same).count();
        let from = lines.len() - same;
        let room = lines.iter_mut().skip(from).find(|l| match row.leg {
            OptionLeg::Ce => l.call.is_none(),
            OptionLeg::Pe => l.put.is_none(),
        });
        let (call, put) = match row.leg {
            OptionLeg::Ce => (Some(row), None),
            OptionLeg::Pe => (None, Some(row)),
        };
        if let Some(line) = room {
            line.call = line.call.or(call);
            line.put = line.put.or(put);
        } else {
            lines.push(Line {
                strike_paise: row.strike_paise,
                call,
                put,
            });
        }
    }
    lines
}

fn cell(class: &str, text: &str) -> String {
    if class.is_empty() {
        format!("<td>{text}</td>")
    } else {
        format!("<td class=\"{class}\">{text}</td>")
    }
}

/// Several columns with one reason in them.
fn gap(columns: usize, why: &str) -> String {
    format!("<td class=\"none gap\" colspan=\"{columns}\">{why}</td>")
}

/// Why a contract has no numbers at all, or `None` when it has some.
fn silent(row: &ChainRow) -> Option<Unknown> {
    if !row.watched {
        Some(Unknown::NotWatched)
    } else if row.updated_ist_ns.is_none() {
        Some(Unknown::NoPacketYet)
    } else {
        None
    }
}

/// How ages are told. They count to now. Whether a contract had gone quiet is
/// judged at the moment the picture was made: it is made once a minute, so
/// judged now every contract would read quiet for most of each minute. A
/// picture that is itself old is judged now, and all of it is grey.
#[derive(Clone, Copy)]
struct Ages {
    now_ist_ns: i64,
    judged_ist_ns: i64,
    old_after_secs: u32,
}

impl Ages {
    fn of(s: &ChainSnapshot, now_ist_ns: i64) -> Self {
        let old = now_ist_ns.saturating_sub(s.built_ist_ns) / NANOS_PER_SEC;
        Self {
            now_ist_ns,
            judged_ist_ns: if old > PICTURE_OLD_AFTER_SECS {
                now_ist_ns
            } else {
                s.built_ist_ns
            },
            old_after_secs: s.old_after_secs,
        }
    }

    fn class(&self, row: &ChainRow) -> &'static str {
        if row.is_old(self.judged_ist_ns, self.old_after_secs) {
            "old"
        } else {
            ""
        }
    }
}

/// `48 s ago`, or a dash.
fn ago(secs: Option<i64>) -> String {
    secs.map_or_else(|| "-".to_owned(), |secs| format!("{} ago", age(secs)))
}

/// [`PRICE_COLUMNS`] of one contract, from the strike outwards.
fn price_cells(row: &ChainRow, ages: &Ages) -> Vec<String> {
    let lot = if row.lot_in_doubt {
        cell("look", &format!("{}?", whole(row.lot)))
    } else {
        cell("", &whole(row.lot))
    };
    let mut cells = vec![lot, cell("", &steps(row))];
    if let Some(why) = silent(row) {
        cells.push(gap(
            PRICE_COLUMNS.len() - COLUMNS_WITHOUT_A_PRICE,
            why.plain(),
        ));
        return cells;
    }
    let held = match row.open_interest {
        OpenInterest::NotHeard => "-".to_owned(),
        OpenInterest::NoneReported => "none reported".to_owned(),
        OpenInterest::Held(n) => grouped(u64::from(n)),
    };
    let volatility = row.greeks.map_or_else(
        |_| "-".to_owned(),
        |g| {
            let percent = fixed(g.implied_volatility * 100.0, 1);
            if percent == "-" {
                percent
            } else {
                percent + "%"
            }
        },
    );
    // A quote can be new while the last trade is hours old, so both are told.
    let now = ages.now_ist_ns.div_euclid(NANOS_PER_SEC);
    let traded = row
        .last_trade_ist_secs
        .map(|at| now.saturating_sub(at).max(0));
    let class = ages.class(row);
    for text in [
        rupees(row.last_paise),
        ago(traded),
        rupees(row.bid_paise),
        rupees(row.ask_paise),
        volatility,
        held,
        row.open_interest_change
            .map_or_else(|_| "-".to_owned(), signed),
        whole(row.day_volume),
        ago(row.age_secs(ages.now_ist_ns)),
    ] {
        cells.push(cell(class, &text));
    }
    cells
}

/// [`GREEK_COLUMNS`] of one contract, from the strike outwards.
fn greek_cells(row: &ChainRow, ages: &Ages) -> Vec<String> {
    if let Some(why) = silent(row) {
        return vec![gap(GREEK_COLUMNS.len(), why.plain())];
    }
    let class = ages.class(row);
    let mut cells = match row.greeks {
        Ok(g) => [
            fixed(g.delta, 3),
            fixed(g.gamma, 5),
            fixed(g.theta_per_day, 2),
            fixed(g.vega_per_vol_point, 2),
            fixed(g.rho_per_rate_point, 2),
        ]
        .iter()
        .map(|text| cell(class, text))
        .collect(),
        Err(why) => vec![gap(GREEKS_ALONE, why.plain())],
    };
    match row.flow {
        // Shares traded and no side known: a 0 would say that nobody bought.
        Ok(f) if f.buyer == 0 && f.seller == 0 && f.not_known > 0 => {
            cells.extend(["-", "-"].map(|t| cell("", t)));
            cells.push(cell("", &grouped(u64::from(f.not_known))));
        }
        Ok(f) => {
            cells.extend([f.buyer, f.seller, f.not_known].map(|n| cell("", &grouped(u64::from(n)))))
        }
        Err(why) => cells.push(gap(SIDES_ALONE, why.plain())),
    }
    cells.push(cell(
        "",
        &format!("<a href=\"/flow/{}\">see</a>", path_part(&row.contract)),
    ));
    cells
}

/// Calls, strike, puts: the calls' `columns` run towards the strike and the
/// puts' away from it. `mark` names the line at the money for a link to it.
fn chain_table(
    mark: &str,
    lines: &[Line<'_>],
    at_the_money: Option<i64>,
    columns: &[&str],
    cells_of: impl Fn(&ChainRow) -> Vec<String>,
) -> String {
    let side = |row: Option<&ChainRow>| {
        row.map_or_else(|| vec![gap(columns.len(), "not listed")], &cells_of)
    };
    let mut out = format!(
        "<div class=\"wide\"><table><tr><th class=\"gap\" colspan=\"{n}\">Calls</th><th></th>\
         <th class=\"gap\" colspan=\"{n}\">Puts</th></tr><tr>",
        n = columns.len()
    );
    for name in columns.iter().rev() {
        out.push_str(&format!("<th>{name}</th>"));
    }
    out.push_str("<th class=\"strike\">Strike</th>");
    for name in columns {
        out.push_str(&format!("<th>{name}</th>"));
    }
    out.push_str("</tr>");
    let mut marked = false;
    for line in lines {
        out.push_str(&if at_the_money != Some(line.strike_paise) {
            "<tr>".to_owned()
        } else if marked {
            "<tr class=\"money\">".to_owned()
        } else {
            marked = true;
            format!("<tr class=\"money\" id=\"{mark}\">")
        });
        out.extend(side(line.call).into_iter().rev());
        out.push_str(&cell("strike", &rupees(Some(line.strike_paise))));
        out.extend(side(line.put));
        out.push_str("</tr>");
    }
    out.push_str("</table></div>");
    out
}

/// `Volatility is missing on 12: 10 no trade today, 2 this contract has ended.`
/// for the contracts that did send something, or nothing.
fn missing_html(
    what: &str,
    rows: &[ChainRow],
    why: impl Fn(&ChainRow) -> Option<Unknown>,
) -> String {
    let reasons: Vec<Unknown> = rows
        .iter()
        .filter(|r| silent(r).is_none())
        .filter_map(why)
        .collect();
    if reasons.is_empty() {
        return String::new();
    }
    let counts: Vec<String> = Unknown::ALL
        .iter()
        .map(|u| (reasons.iter().filter(|r| *r == u).count(), u))
        .filter(|(n, _)| *n > 0)
        .map(|(n, u)| format!("{n} {}", u.plain()))
        .collect();
    format!(
        "<p class=\"none\">{what} is missing on {}: {}.</p>",
        reasons.len(),
        counts.join(", ")
    )
}

/// The other expiries of the same name.
fn expiries_html(s: &ChainSnapshot, g: &ChainGroup) -> String {
    let mut out = String::from("<p><a href=\"/chain\">All names</a> | Last day:");
    for other in s.groups.iter().filter(|o| o.underlying == g.underlying) {
        let text = expiry_text(other.expiry_ymd);
        out.push_str(&if other.expiry_ymd == g.expiry_ymd {
            format!(" <b>{text}</b>")
        } else {
            format!(" <a href=\"{}\">{text}</a>", link_of(other))
        });
    }
    out.push_str("</p>");
    out
}

fn group_html(s: &ChainSnapshot, g: &ChainGroup, ban: &FnoBanView, now_ist_ns: i64) -> String {
    let rows = s.rows_of(g);
    let lines = lines_of(rows);
    let money = g.at_the_money_paise.ok();
    let ages = Ages::of(s, now_ist_ns);
    let mut out = STYLE.to_owned();
    out.push_str(&expiries_html(s, g));
    out.push_str(&heading(s, now_ist_ns));
    out.push_str(&ban_html_with_segment(
        g,
        rows.first().map(|r| r.segment),
        ban,
    ));
    out.push_str(&match (g.spot_paise, g.spot_trade_ist_secs) {
        (Some(_), Some(at)) => format!(
            "<p>Price now <b>{}</b>, traded at {}. ",
            rupees(g.spot_paise),
            when(at, s)
        ),
        (Some(_), None) => format!("<p>Price now <b>{}</b>. ", rupees(g.spot_paise)),
        (None, _) => format!("<p>Price now: {}. ", Unknown::NoSpot.plain()),
    });
    out.push_str(&match g.at_the_money_paise {
        Ok(strike) => format!(
            "Strike at the money <b>{}</b> (<a href=\"#price\">go to its prices</a>, \
             <a href=\"#greek\">to its Greeks</a>). ",
            rupees(Some(strike))
        ),
        Err(why) => format!("Strike at the money: {}. ", why.plain()),
    });
    out.push_str(&match g.ends_ist_secs {
        Ok(end) => format!(
            "These options {} trading at {} on {}. ",
            if end <= now_ist_ns.div_euclid(NANOS_PER_SEC) {
                "stopped"
            } else {
                "stop"
            },
            ist_clock(end),
            ist_date(end)
        ),
        Err(why) => format!("When they stop trading: {}. ", why.plain()),
    });
    out.push_str(&format!(
        "{} strikes. We listen to {} of the {} options the exchange lists.</p>",
        g.strikes_listed, g.contracts_watched, g.contracts_listed
    ));
    out.push_str(&pcr_html(&g.pcr));
    if let Some(at) = quiet_since(s, g) {
        out.push_str(&format!(
            "<p class=\"look\">Nothing has come for these options since {}. The puts against \
             calls numbers above are from then.</p>",
            ist_clock(at.div_euclid(NANOS_PER_SEC))
        ));
    }
    out.push_str(&day_line(&g.history));

    out.push_str(&format!(
        "<h2>Prices</h2><p>ATM is the strike nearest the price now. ITM-2 is two strikes in the \
         money, OTM+5 is five strikes out of it. A dash means not known or no trade today. Open \
         interest and traded are counted in shares, not in lots. The numbers are made once a \
         minute. Grey means no update had come for over {} seconds when they were made.</p>",
        s.old_after_secs
    ));
    if rows.iter().any(|r| r.differs_from_grid) {
        out.push_str(
            "<p>* counted along the strikes the exchange lists; they are not evenly spaced \
             here.</p>",
        );
    }
    if rows.iter().any(|r| r.lot_in_doubt) {
        out.push_str(
            "<p class=\"look\">A lot size with a ? does not fit what traded at the last check.</p>",
        );
    }
    out.push_str(&chain_table("price", &lines, money, &PRICE_COLUMNS, |r| {
        price_cells(r, &ages)
    }));
    out.push_str(&missing_html("Volatility", rows, |r| r.greeks.err()));
    out.push_str(&missing_html("Change in open interest", rows, |r| {
        r.open_interest_change.err()
    }));

    out.push_str(&format!(
        "<h2>Greeks, and who started the trades</h2><p>Our own calculation, for one share; for a \
         lot, multiply by the lot. Theta is rupees lost or gained in a day, vega is rupees for \
         one point of volatility, rho is rupees for one point of interest rate. By buyers, by \
         sellers and not known are the shares traded in the minute that began at {}; \
         <a href=\"/flow\">see</a> opens the whole day.",
        ist_clock(s.minute_ist_secs)
    ));
    let from = |want: PriceFrom| {
        rows.iter()
            .filter(|r| r.greeks.is_ok_and(|g| g.price_from == want))
            .count()
    };
    let (trade, middle) = (from(PriceFrom::Trade), from(PriceFrom::Middle));
    if trade + middle > 0 {
        out.push_str(&format!(
            " Worked out from the last trade on {trade} options, and from halfway between the \
             bid and the ask on {middle}."
        ));
    }
    out.push_str("</p>");
    out.push_str(&chain_table("greek", &lines, money, &GREEK_COLUMNS, |r| {
        greek_cells(r, &ages)
    }));
    out
}

const PAGE_KEPT_SECS: u64 = 3;
/// How long a drawn page is kept.
const PAGE_KEPT_FOR: Duration = Duration::from_secs(PAGE_KEPT_SECS);
/// Most drawn pages kept. The rate limit allows fewer in [`PAGE_KEPT_FOR`].
const PAGES_KEPT: usize = 32;

struct DrawnPage {
    name: Arc<str>,
    expiry_ymd: u32,
    drawn: Instant,
    body: Arc<str>,
}

struct SnapshotEntry {
    /// Exact snapshot allocation identity (`Weak::upgrade` + `Arc::ptr_eq`,
    /// matching `flow_page.rs`), immune to ABA reuse and equal `built_ist_ns`.
    snapshot: Weak<ChainSnapshot>,
    /// Publisher-owned monotonic sequence (`publish_seq` from
    /// [`latest_option_chain_with_day`]), independent of wall-clock
    /// `built_ist_ns` and reader arrival order.
    seq: u64,
}

struct DrawnPagesInner {
    shed_seen: u64,
    latest_snapshot: Weak<ChainSnapshot>,
    latest_seq: u64,
    pages: Vec<DrawnPage>,
    /// Snapshot identity and publisher sequence paired 1:1 with `pages[i]`.
    snapshots: Vec<SnapshotEntry>,
}

/// The pages drawn in the last few seconds. Only names that exist are kept, so
/// a stranger's made-up names take no room. O([`PAGES_KEPT`]) a look.
struct DrawnPages {
    inner: Mutex<DrawnPagesInner>,
    shed_seen: AtomicU64,
}

static DRAWN: DrawnPages = DrawnPages::new_at(0);

impl DrawnPages {
    const fn new_at(generation: u64) -> Self {
        Self {
            inner: Mutex::new(DrawnPagesInner {
                shed_seen: generation,
                latest_snapshot: Weak::new(),
                latest_seq: 0,
                pages: Vec::new(),
                snapshots: Vec::new(),
            }),
            shed_seen: AtomicU64::new(generation),
        }
    }

    fn shed_locked(
        &self,
        inner: &mut DrawnPagesInner,
        generation: u64,
    ) -> Option<(Vec<DrawnPage>, Vec<SnapshotEntry>)> {
        if generation > inner.shed_seen {
            let pages = std::mem::take(&mut inner.pages);
            let snapshots = std::mem::take(&mut inner.snapshots);
            inner.latest_snapshot = Weak::new();
            inner.shed_seen = generation;
            self.shed_seen.store(generation, Ordering::Release);
            return Some((pages, snapshots));
        }
        None
    }

    /// Empties and shrinks the page cache when `memory_watchdog::shed_generation()`
    /// advances strictly past the last observed generation.
    fn shed_if_signalled(&self, generation: u64) {
        if self.shed_seen.load(Ordering::Acquire) < generation {
            let displaced = {
                let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
                self.shed_locked(&mut inner, generation)
            };
            drop(displaced);
        }
    }

    fn get_for_snapshot(
        &self,
        name: &str,
        expiry_ymd: u32,
        snapshot: &Arc<ChainSnapshot>,
        publish_seq: u64,
        now: Instant,
        generation: u64,
    ) -> Option<Arc<str>> {
        let (hit, displaced) = {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let displaced = self.shed_locked(&mut inner, generation);
            // Reject unsequenced or stale snapshots without mutating `latest_seq`
            // so delayed older requests never lock out newer snapshot caching.
            let hit = if publish_seq == 0 || publish_seq < inner.latest_seq {
                None
            } else if publish_seq > inner.latest_seq {
                inner.latest_seq = publish_seq;
                inner.latest_snapshot = Arc::downgrade(snapshot);
                None
            } else {
                inner
                    .pages
                    .iter()
                    .zip(inner.snapshots.iter())
                    .find(|(p, s)| {
                        p.expiry_ymd == expiry_ymd
                            && *p.name == *name
                            && s.seq == publish_seq
                            && s.snapshot
                                .upgrade()
                                .is_some_and(|alive| Arc::ptr_eq(&alive, snapshot))
                    })
                    .filter(|(p, _)| now.saturating_duration_since(p.drawn) < PAGE_KEPT_FOR)
                    .map(|(p, _)| Arc::clone(&p.body))
            };
            (hit, displaced)
        };
        drop(displaced);
        hit
    }

    fn put_locked(
        inner: &mut DrawnPagesInner,
        page: DrawnPage,
        snapshot: &Arc<ChainSnapshot>,
        publish_seq: u64,
    ) {
        // Never allow an unsequenced or out-of-order late render from an older
        // publisher sequence to replace, co-exist behind, or mutate `latest_seq`.
        if publish_seq == 0 || publish_seq < inner.latest_seq {
            return;
        }
        if publish_seq > inner.latest_seq {
            inner.latest_seq = publish_seq;
            inner.latest_snapshot = Arc::downgrade(snapshot);
        } else {
            if inner
                .latest_snapshot
                .upgrade()
                .is_some_and(|alive| !Arc::ptr_eq(&alive, snapshot))
            {
                return;
            }
            inner.latest_snapshot = Arc::downgrade(snapshot);
        }
        let mut idx = 0usize;
        while idx < inner.pages.len() {
            let fresh =
                page.drawn.saturating_duration_since(inner.pages[idx].drawn) < PAGE_KEPT_FOR;
            let alive = inner.snapshots[idx].snapshot.upgrade().is_some();
            let same_key_and_older_or_eq = inner.pages[idx].expiry_ymd == page.expiry_ymd
                && inner.pages[idx].name == page.name
                && inner.snapshots[idx].seq <= publish_seq;
            let superseded_snapshot = inner.snapshots[idx].seq < publish_seq;
            if fresh && alive && !same_key_and_older_or_eq && !superseded_snapshot {
                idx += 1;
            } else {
                inner.pages.swap_remove(idx);
                inner.snapshots.swap_remove(idx);
            }
        }
        if inner.pages.len() < PAGES_KEPT {
            inner.pages.push(page);
            inner.snapshots.push(SnapshotEntry {
                snapshot: Arc::downgrade(snapshot),
                seq: publish_seq,
            });
        }
    }

    fn put_for_snapshot(
        &self,
        page: DrawnPage,
        snapshot: &Arc<ChainSnapshot>,
        publish_seq: u64,
        generation: u64,
    ) {
        let (displaced, unused_page) = {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let displaced = self.shed_locked(&mut inner, generation);
            if generation < inner.shed_seen {
                (displaced, Some(page))
            } else {
                Self::put_locked(&mut inner, page, snapshot, publish_seq);
                (displaced, None)
            }
        };
        drop(unused_page);
        drop(displaced);
    }

    #[cfg(test)]
    fn test_sentinel_snapshot() -> &'static Arc<ChainSnapshot> {
        static TEST_SNAPSHOT: std::sync::LazyLock<Arc<ChainSnapshot>> =
            std::sync::LazyLock::new(|| {
                Arc::new(ChainSnapshot {
                    minute_ist_secs: 0,
                    built_ist_ns: 0,
                    since_ist_ns: None,
                    packets_missed: 0,
                    unplaced: 0,
                    old_after_secs: 5,
                    groups: Vec::new(),
                    rows: Vec::new(),
                })
            });
        &TEST_SNAPSHOT
    }

    #[cfg(test)]
    fn get_at(
        &self,
        name: &str,
        expiry_ymd: u32,
        now: Instant,
        generation: u64,
    ) -> Option<Arc<str>> {
        self.get_for_snapshot(
            name,
            expiry_ymd,
            Self::test_sentinel_snapshot(),
            1,
            now,
            generation,
        )
    }

    #[cfg(test)]
    fn put_at(&self, page: DrawnPage, generation: u64) {
        self.put_for_snapshot(page, Self::test_sentinel_snapshot(), 1, generation);
    }
}

fn rendered_page_or_unavailable(title: &str, rendered: Option<Arc<str>>) -> Response {
    match rendered {
        Some(body) => plain_page(StatusCode::OK, title, REFRESH_SECS, &body),
        None => plain_page(
            StatusCode::SERVICE_UNAVAILABLE,
            title,
            REFRESH_SECS,
            "<p class=\"look\">This page could not be drawn in time. It tries again by itself.</p>",
        ),
    }
}

/// Resolves the IST calendar date for F&O ban lookup on an option-chain
/// snapshot. Uses `snapshot_ist_day` (IST epoch days) when valid and
/// non-negative so a post-midnight snapshot of session day `D` reads day `D`'s
/// ban list; falls back to the `07:30 IST` session-day rollover of `now_ist_ns`.
#[must_use]
pub fn ban_date_for_snapshot(snapshot_ist_day: i64, now_ist_ns: i64) -> chrono::NaiveDate {
    if snapshot_ist_day >= 0
        && let Some(secs) = snapshot_ist_day.checked_mul(SECS_PER_DAY)
        && let Some(dt) = chrono::DateTime::from_timestamp(secs, 0)
    {
        return dt.date_naive();
    }
    use chrono::Timelike;
    let dt = chrono::DateTime::from_timestamp(now_ist_ns.div_euclid(NANOS_PER_SEC), 0)
        .unwrap_or_default();
    let ist_sod = dt.num_seconds_from_midnight();
    tickvault_common::session_window::archive_session_day_0730(dt.date_naive(), ist_sod)
}

/// Extracts the IST epoch day number from a published `(ChainSnapshot, FlowDay)`
/// pair, or `-1` when neither carries a positive timestamp so
/// [`ban_date_for_snapshot`] falls back to the `07:30 IST` rollover clock.
fn snapshot_ist_day_num(
    snapshot: &ChainSnapshot,
    flow_day: &tickvault_common::option_chain::flow::day::FlowDay,
) -> i64 {
    if snapshot.minute_ist_secs > 0 {
        snapshot.minute_ist_secs.div_euclid(SECS_PER_DAY)
    } else if let Some(until) = flow_day.until().filter(|&secs| secs > 0) {
        until.div_euclid(SECS_PER_DAY)
    } else {
        -1
    }
}

/// The kept page of `name`, expiry and exact `snapshot` identity, or a new one
/// from `draw`, which gets the snapshot day's ban list and the time now.
async fn page_of(
    title: &str,
    name: Arc<str>,
    expiry_ymd: u32,
    snapshot: Arc<ChainSnapshot>,
    snapshot_day_num: i64,
    publish_seq: u64,
    draw: impl FnOnce(&ChainSnapshot, &FnoBanView, i64) -> String + Send + 'static,
) -> Response {
    let generation = tickvault_storage::memory_watchdog::shed_generation();
    if let Some(body) = DRAWN.get_for_snapshot(
        &name,
        expiry_ymd,
        &snapshot,
        publish_seq,
        Instant::now(),
        generation,
    ) {
        return plain_page(StatusCode::OK, title, REFRESH_SECS, &body);
    }
    let rendered = crate::response_cache::run_blocking_bounded(move || {
        let gen_now = tickvault_storage::memory_watchdog::shed_generation();
        let now = now_ist_ns();
        let today = ban_date_for_snapshot(snapshot_day_num, now);
        let ban = load_ban_view(FilePath::new(FNO_UNDERLYING_ARTIFACT_DIR), today);
        let body: Arc<str> = Arc::from(draw(&snapshot, &ban, now));
        let put_gen = tickvault_storage::memory_watchdog::shed_generation();
        if put_gen > gen_now {
            DRAWN.shed_if_signalled(put_gen);
        } else if latest_option_chain_with_day()
            .is_some_and(|(_, _, latest_seq)| latest_seq == publish_seq)
        {
            DRAWN.put_for_snapshot(
                DrawnPage {
                    name,
                    expiry_ymd,
                    drawn: Instant::now(),
                    body: Arc::clone(&body),
                },
                &snapshot,
                publish_seq,
                put_gen,
            );
        }
        body
    })
    .await;
    rendered_page_or_unavailable(title, rendered)
}

/// Every name we listen to.
// TEST-EXEMPT: covered by test_chain_pages_answer_before_the_first_picture (tests/route_coverage.rs).
pub async fn chain_list() -> Response {
    const TITLE: &str = "Option chain";
    match latest_option_chain_with_day() {
        // No underlying has an empty name or expiry 0.
        Some((s, flow_day, publish_seq)) => {
            let snapshot_day_num = snapshot_ist_day_num(&s, &flow_day);
            page_of(
                TITLE,
                Arc::from(""),
                0,
                s,
                snapshot_day_num,
                publish_seq,
                list_html,
            )
            .await
        }
        None => plain_page(StatusCode::OK, TITLE, REFRESH_SECS, NONE_YET),
    }
}

/// `?expiry=20261229`; the nearest one without it.
#[derive(Debug, Default, Deserialize)]
pub struct ChainQuery {
    pub expiry: Option<String>,
}

/// The whole chain of one name. 404 for a name or expiry that is not there.
// TEST-EXEMPT: covered by test_chain_pages_answer_before_the_first_picture (tests/route_coverage.rs).
pub async fn chain_of(Path(name): Path<String>, Query(asked): Query<ChainQuery>) -> Response {
    // An expiry that is not a number is not one of ours.
    let expiry = asked.expiry.map(|e| e.parse::<u32>().unwrap_or(0));
    let picture = latest_option_chain_with_day();
    let found = picture.as_ref().and_then(|(s, flow_day, publish_seq)| {
        let g = s.group_named(&name, expiry)?;
        let snapshot_day_num = snapshot_ist_day_num(s, flow_day);
        Some((
            Arc::clone(s),
            Arc::clone(&g.underlying),
            g.expiry_ymd,
            snapshot_day_num,
            *publish_seq,
        ))
    });
    match found {
        Some((s, name, expiry_ymd, snapshot_day_num, publish_seq)) => {
            let title = format!("{name} {}", expiry_text(expiry_ymd));
            let key = Arc::clone(&name);
            page_of(
                &title,
                key,
                expiry_ymd,
                s,
                snapshot_day_num,
                publish_seq,
                move |s, ban, now| {
                    s.group_named(&name, Some(expiry_ymd))
                        .map_or_else(String::new, |g| group_html(s, g, ban, now))
                },
            )
            .await
        }
        None => plain_page(
            StatusCode::NOT_FOUND,
            "Option chain",
            REFRESH_SECS,
            "<p>There is no chain under that name and last day now. <a href=\"/chain\">All \
             names</a></p>",
        ),
    }
}

#[cfg(test)]
fn ban_html(g: &ChainGroup, ban: &FnoBanView) -> String {
    ban_html_with_segment(g, None, ban)
}

#[cfg(test)]
#[path = "option_chain_page_tests.rs"]
mod tests;

#[cfg(test)]
mod wave42_tests {
    use super::*;

    fn empty_snapshot(built_ist_ns: i64) -> Arc<ChainSnapshot> {
        Arc::new(ChainSnapshot {
            minute_ist_secs: 0,
            built_ist_ns,
            since_ist_ns: None,
            packets_missed: 0,
            unplaced: 0,
            old_after_secs: 5,
            groups: Vec::new(),
            rows: Vec::new(),
        })
    }

    #[test]
    fn test_wave42_option_chain_drawn_cache_clears_on_shed_generation() {
        let pages = DrawnPages::new_at(0);
        let now = Instant::now();
        pages.put_at(
            DrawnPage {
                name: Arc::from("NIFTY"),
                expiry_ymd: 20_261_229,
                drawn: now,
                body: Arc::from("<p>chain</p>"),
            },
            0,
        );
        // Same generation keeps cached page.
        pages.shed_if_signalled(0);
        assert_eq!(
            pages.get_at("NIFTY", 20_261_229, now, 0).as_deref(),
            Some("<p>chain</p>")
        );
        // Advancing shed generation clears immediately.
        pages.shed_if_signalled(1);
        assert!(pages.get_at("NIFTY", 20_261_229, now, 1).is_none());
        assert_eq!(
            pages
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pages
                .len(),
            0
        );
        // Subsequent entry under generation 1 stays until generation 2.
        pages.put_at(
            DrawnPage {
                name: Arc::from("BANKNIFTY"),
                expiry_ymd: 20_261_229,
                drawn: now,
                body: Arc::from("<p>bn</p>"),
            },
            1,
        );
        pages.shed_if_signalled(1);
        assert_eq!(
            pages.get_at("BANKNIFTY", 20_261_229, now, 1).as_deref(),
            Some("<p>bn</p>")
        );

        // Older generation (0 < 1) must NEVER rewind shed_seen, clear fresh gen-1 HTML,
        // or insert stale pre-shed HTML after gen 1.
        pages.shed_if_signalled(0);
        assert_eq!(pages.shed_seen.load(Ordering::Acquire), 1);
        assert_eq!(
            pages
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .shed_seen,
            1
        );
        assert_eq!(
            pages.get_at("BANKNIFTY", 20_261_229, now, 0).as_deref(),
            Some("<p>bn</p>")
        );
        pages.put_at(
            DrawnPage {
                name: Arc::from("STALE"),
                expiry_ymd: 20_261_229,
                drawn: now,
                body: Arc::from("<p>stale</p>"),
            },
            0,
        );
        assert!(pages.get_at("STALE", 20_261_229, now, 1).is_none());

        // After gen 2 clears the cache, a stale gen-1 put_at leaves it empty.
        pages.shed_if_signalled(2);
        pages.put_at(
            DrawnPage {
                name: Arc::from("PRE-SHED"),
                expiry_ymd: 20_261_229,
                drawn: now,
                body: Arc::from("<p>old</p>"),
            },
            1,
        );
        assert_eq!(
            pages
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pages
                .len(),
            0
        );
        assert_eq!(pages.shed_seen.load(Ordering::Acquire), 2);
    }

    #[test]
    fn test_wave43_option_chain_drawn_cache_uses_snapshot_identity_and_monotonic_seq() {
        let pages = DrawnPages::new_at(0);
        let now = Instant::now();
        let snap1 = empty_snapshot(2_000);
        let snap2 = empty_snapshot(3_000);

        let seq1 = 1u64;
        assert!(
            pages
                .get_for_snapshot("NIFTY", 20_261_229, &snap1, seq1, now, 0)
                .is_none()
        );
        pages.put_for_snapshot(
            DrawnPage {
                name: Arc::from("NIFTY"),
                expiry_ymd: 20_261_229,
                drawn: now,
                body: Arc::from("<p>snap-1</p>"),
            },
            &snap1,
            seq1,
            0,
        );
        // Same Arc<ChainSnapshot> and publish_seq hits cache within TTL.
        assert_eq!(
            pages
                .get_for_snapshot("NIFTY", 20_261_229, &snap1, seq1, now, 0)
                .as_deref(),
            Some("<p>snap-1</p>")
        );

        // Fresh snapshot misses IMMEDIATELY (0ms elapsed, no 3s stale HTML).
        let seq2 = 2u64;
        assert!(
            pages
                .get_for_snapshot("NIFTY", 20_261_229, &snap2, seq2, now, 0)
                .is_none()
        );
        pages.put_for_snapshot(
            DrawnPage {
                name: Arc::from("NIFTY"),
                expiry_ymd: 20_261_229,
                drawn: now,
                body: Arc::from("<p>snap-2</p>"),
            },
            &snap2,
            seq2,
            0,
        );
        assert_eq!(
            pages
                .get_for_snapshot("NIFTY", 20_261_229, &snap2, seq2, now, 0)
                .as_deref(),
            Some("<p>snap-2</p>")
        );
        // Out-of-order late write from older snapshot must NOT clobber newer snapshot HTML.
        pages.put_for_snapshot(
            DrawnPage {
                name: Arc::from("NIFTY"),
                expiry_ymd: 20_261_229,
                drawn: now,
                body: Arc::from("<p>late-stale</p>"),
            },
            &snap1,
            seq1,
            0,
        );
        assert_eq!(
            pages
                .get_for_snapshot("NIFTY", 20_261_229, &snap2, seq2, now, 0)
                .as_deref(),
            Some("<p>snap-2</p>")
        );

        // Backward NTP wall-clock step (`built_ist_ns` drops 3_000 -> 500) must still
        // invalidate stale HTML AND cache the newer snapshot cleanly.
        let snap_ntp_back = empty_snapshot(500);
        let seq_ntp = 3u64;
        assert!(
            pages
                .get_for_snapshot("NIFTY", 20_261_229, &snap_ntp_back, seq_ntp, now, 0)
                .is_none()
        );
        pages.put_for_snapshot(
            DrawnPage {
                name: Arc::from("NIFTY"),
                expiry_ymd: 20_261_229,
                drawn: now,
                body: Arc::from("<p>ntp-back</p>"),
            },
            &snap_ntp_back,
            seq_ntp,
            0,
        );
        assert_eq!(
            pages
                .get_for_snapshot("NIFTY", 20_261_229, &snap_ntp_back, seq_ntp, now, 0)
                .as_deref(),
            Some("<p>ntp-back</p>")
        );

        // Two distinct snapshots with equal `built_ist_ns == 0` must never collide.
        let snap_zero_a = empty_snapshot(0);
        let snap_zero_b = empty_snapshot(0);
        let seq_za = 4u64;
        let seq_zb = 5u64;
        assert!(
            pages
                .get_for_snapshot("NIFTY", 20_261_229, &snap_zero_a, seq_za, now, 0)
                .is_none()
        );
        pages.put_for_snapshot(
            DrawnPage {
                name: Arc::from("NIFTY"),
                expiry_ymd: 20_261_229,
                drawn: now,
                body: Arc::from("<p>zero-a</p>"),
            },
            &snap_zero_a,
            seq_za,
            0,
        );
        assert_eq!(
            pages
                .get_for_snapshot("NIFTY", 20_261_229, &snap_zero_a, seq_za, now, 0)
                .as_deref(),
            Some("<p>zero-a</p>")
        );
        assert!(
            pages
                .get_for_snapshot("NIFTY", 20_261_229, &snap_zero_b, seq_zb, now, 0)
                .is_none(),
            "distinct snapshot with equal built_ist_ns==0 must miss immediately"
        );
        pages.put_for_snapshot(
            DrawnPage {
                name: Arc::from("NIFTY"),
                expiry_ymd: 20_261_229,
                drawn: now,
                body: Arc::from("<p>zero-b</p>"),
            },
            &snap_zero_b,
            seq_zb,
            0,
        );
        assert_eq!(
            pages
                .get_for_snapshot("NIFTY", 20_261_229, &snap_zero_b, seq_zb, now, 0)
                .as_deref(),
            Some("<p>zero-b</p>")
        );

        let inner = pages.inner.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(inner.pages.len(), 1);
        assert_eq!(inner.snapshots.len(), 1);
    }

    #[tokio::test]
    async fn test_wave45_option_chain_page_publish_seq_and_api_bounded_blocking_nofollow() {
        let now = Instant::now();
        let pages = DrawnPages::new_at(0);
        let snap1 = empty_snapshot(1_000);
        let snap2 = empty_snapshot(2_000);
        let snap2_other = empty_snapshot(2_000);
        let mk = |body: &str| DrawnPage {
            name: Arc::from("NIFTY"),
            expiry_ymd: 20_261_229,
            drawn: now,
            body: Arc::from(body),
        };

        // 1. Unsequenced publish_seq == 0 is rejected cleanly without advancing latest_seq.
        assert!(
            pages
                .get_for_snapshot("NIFTY", 20_261_229, &snap1, 0, now, 0)
                .is_none()
        );
        pages.put_for_snapshot(mk("seq-0"), &snap1, 0, 0);
        assert_eq!(
            pages
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .latest_seq,
            0
        );

        // 2. Rollover race regression (60s cache brick fix): snap2 (seq=2) enters cache first,
        //    then delayed snap1 (seq=1) arrives on both get and put; snap2 stays cached and active.
        assert!(
            pages
                .get_for_snapshot("NIFTY", 20_261_229, &snap2, 2, now, 0)
                .is_none()
        );
        pages.put_for_snapshot(mk("<p>snap-2</p>"), &snap2, 2, 0);
        assert!(
            pages
                .get_for_snapshot("NIFTY", 20_261_229, &snap1, 1, now, 0)
                .is_none(),
            "delayed older publish_seq=1 must miss without mutating latest_seq"
        );
        pages.put_for_snapshot(mk("<p>late-snap-1</p>"), &snap1, 1, 0);
        assert_eq!(
            pages
                .get_for_snapshot("NIFTY", 20_261_229, &snap2, 2, now, 0)
                .as_deref(),
            Some("<p>snap-2</p>"),
            "delayed older snapshot must NEVER brick caching of newer snapshot"
        );

        // 3. Mismatched Arc with same publish_seq while latest_snapshot is alive is refused.
        pages.put_for_snapshot(mk("<p>forged-same-seq</p>"), &snap2_other, 2, 0);
        assert_eq!(
            pages
                .get_for_snapshot("NIFTY", 20_261_229, &snap2, 2, now, 0)
                .as_deref(),
            Some("<p>snap-2</p>")
        );

        // 4. Direct put advancing publish_seq > latest_seq succeeds cleanly.
        let snap3 = empty_snapshot(3_000);
        pages.put_for_snapshot(mk("<p>snap-3</p>"), &snap3, 3, 0);
        assert_eq!(
            pages
                .get_for_snapshot("NIFTY", 20_261_229, &snap3, 3, now, 0)
                .as_deref(),
            Some("<p>snap-3</p>")
        );

        // 5. Typed 503 Service Unavailable on bounded blocking timeout + 200 OK on success.
        assert_eq!(
            rendered_page_or_unavailable("Option chain", Some(Arc::from("<p>ok</p>"))).status(),
            StatusCode::OK
        );
        assert_eq!(
            rendered_page_or_unavailable("Option chain", None).status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(
            crate::response_cache::run_blocking_with_timeout(Duration::from_millis(15), || {
                std::thread::sleep(Duration::from_millis(90));
                1u8
            })
            .await
            .is_none()
        );

        // 6. Shared O_NOFOLLOW + fail-closed capped read across debug, fno_stocks,
        //    stock_movers, and overnight_view.
        let dir =
            std::env::temp_dir().join(format!("tv-wave45-api-nofollow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let regular = dir.join("sample.json");
        std::fs::write(&regular, b"123456").expect("write regular");

        let mut f_ok = super::super::debug::open_regular_nofollow(&regular).expect("open regular");
        assert_eq!(
            super::super::debug::read_regular_file_capped(&mut f_ok, 6).expect("within cap"),
            b"123456"
        );
        let mut f_over =
            super::super::debug::open_regular_nofollow(&regular).expect("open regular 2");
        assert!(
            super::super::debug::read_regular_file_capped(&mut f_over, 5).is_err(),
            "read_regular_file_capped must fail closed when bytes exceed max_bytes"
        );

        #[cfg(unix)]
        {
            let date = "2026-12-27";
            let target = dir.join("real-target.json");
            std::fs::write(
                &target,
                br#"{"date":"2026-12-27","not_comparable":[[101,1]]}"#,
            )
            .expect("write target");
            let fno_link = dir.join(format!("fno-underlyings-{date}.json"));
            let map_link = dir.join(format!(
                "{}{date}.json",
                super::super::stock_movers::INDEX_MAPPING_PREFIX
            ));
            let ov_link =
                dir.join(tickvault_common::overnight_changes::overnight_record_file_name(date));
            std::os::unix::fs::symlink(&target, &fno_link).expect("fno symlink");
            std::os::unix::fs::symlink(&target, &map_link).expect("mapping symlink");
            std::os::unix::fs::symlink(&target, &ov_link).expect("overnight symlink");

            assert!(
                super::super::fno_stocks::load_fno_underlyings(&fno_link).is_none(),
                "fno_stocks must refuse symlink via O_NOFOLLOW"
            );
            assert!(
                super::super::stock_movers::load_memberships(&dir, date).is_none(),
                "stock_movers must refuse symlink via O_NOFOLLOW"
            );
            assert!(
                super::super::overnight_view::not_comparable(&dir, date)
                    .await
                    .is_empty(),
                "overnight_view must refuse symlink via O_NOFOLLOW"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_wave48_option_chain_excludes_mcx_comm_from_nse_fno_ban_text() {
        use tickvault_common::constants::{EXCHANGE_SEGMENT_MCX_COMM, EXCHANGE_SEGMENT_NSE_FNO};
        use tickvault_common::option_chain::blank_row;

        let ban_view = FnoBanView {
            state: "listed".to_owned(),
            banned: vec!["GOLD".to_owned(), "SAIL".to_owned()],
            text: "ban list".to_owned(),
        };
        let mut mcx_row = blank_row(900_001, 7_500_000, OptionLeg::Ce);
        mcx_row.segment = EXCHANGE_SEGMENT_MCX_COMM;
        let mut nse_row = blank_row(100_001, 15_000, OptionLeg::Ce);
        nse_row.segment = EXCHANGE_SEGMENT_NSE_FNO;

        let make_group = |name: &str, seg: u8, rows: std::ops::Range<usize>| ChainGroup {
            underlying: Arc::from(name),
            underlying_key: Some((1, seg)),
            option_segment: seg,
            kind: DerivativeKind::Stock,
            expiry_ymd: 20_261_229,
            ends_ist_secs: Err(Unknown::NoClosingTime),
            spot_paise: None,
            spot_trade_ist_secs: None,
            at_the_money_paise: Err(Unknown::NoSpot),
            strikes_listed: 1,
            contracts_listed: 1,
            contracts_watched: 1,
            pcr: Pcr::default(),
            history: Arc::from([]),
            rows,
        };

        let snap = ChainSnapshot {
            minute_ist_secs: 0,
            built_ist_ns: 1_798_103_107 * NANOS_PER_SEC,
            since_ist_ns: None,
            packets_missed: 0,
            unplaced: 0,
            old_after_secs: 5,
            groups: vec![
                // Even if option_segment were NSE_FNO, row segment MCX_COMM must exclude ban text.
                make_group("GOLD", EXCHANGE_SEGMENT_NSE_FNO, 0..1),
                // Empty-rows MCX_COMM group falls back to option_segment and also excludes ban text.
                make_group("SILVER", EXCHANGE_SEGMENT_MCX_COMM, 1..1),
                // Genuine NSE_FNO stock keeps ban badge + ban text.
                make_group("SAIL", EXCHANGE_SEGMENT_NSE_FNO, 1..2),
            ],
            rows: vec![mcx_row, nse_row],
        };

        assert!(!is_banned(&snap, &snap.groups[0], &ban_view));
        assert!(!is_banned(&snap, &snap.groups[1], &ban_view));
        assert!(is_banned(&snap, &snap.groups[2], &ban_view));

        let mcx_page = group_html(&snap, &snap.groups[0], &ban_view, snap.built_ist_ns);
        assert!(!mcx_page.contains("F&amp;O ban"), "{mcx_page}");
        let mcx_empty_page = group_html(&snap, &snap.groups[1], &ban_view, snap.built_ist_ns);
        assert!(!mcx_empty_page.contains("F&amp;O ban"), "{mcx_empty_page}");
        let nse_page = group_html(&snap, &snap.groups[2], &ban_view, snap.built_ist_ns);
        assert!(nse_page.contains("In today's F&amp;O ban"), "{nse_page}");

        let list = list_html(&snap, &ban_view, snap.built_ist_ns);
        assert!(
            !list.contains("GOLD</a> <span class=\"look\">BAN</span>"),
            "{list}"
        );
        assert!(
            list.contains("SAIL</a> <span class=\"look\">BAN</span>"),
            "{list}"
        );
    }

    #[test]
    fn test_wave49_day_line_saturating_sub_no_overflow_on_extreme_timestamps() {
        let pt = |minute_ist_secs, by_open_interest| DayPoint {
            minute_ist_secs,
            by_open_interest,
            by_volume: None,
        };
        // Extreme i64::MIN -> i64::MAX span must saturate cleanly without overflow.
        let extreme = [
            pt(i64::MIN, Some(0.85)),
            pt(0, Some(1.05)),
            pt(i64::MAX, Some(1.25)),
        ];
        let svg = day_line(&extreme);
        assert!(svg.starts_with("<svg "), "{svg}");
        assert!(svg.contains("lowest 0.85") && svg.contains("highest 1.25"));

        // Non-monotonic extreme jump (at = i64::MIN after b = i64::MAX) must also
        // saturate cleanly without signed underflow panic.
        let non_monotonic = [
            pt(i64::MIN, Some(0.90)),
            pt(i64::MAX, Some(1.10)),
            pt(i64::MIN + 60, Some(1.00)),
            pt(i64::MAX, Some(1.20)),
        ];
        let svg2 = day_line(&non_monotonic);
        assert!(svg2.starts_with("<svg "), "{svg2}");
    }

    #[test]
    fn test_wave50_drawn_pages_shed_returns_and_drops_displaced_outside_lock() {
        let pages = DrawnPages::new_at(0);
        let now = Instant::now();
        let snap = empty_snapshot(1_000);
        pages.put_for_snapshot(
            DrawnPage {
                name: Arc::from("NIFTY"),
                expiry_ymd: 20_261_229,
                drawn: now,
                body: Arc::from("<html>chain</html>"),
            },
            &snap,
            1,
            0,
        );
        assert!(
            pages
                .get_for_snapshot("NIFTY", 20_261_229, &snap, 1, now, 0)
                .is_some()
        );

        let displaced = {
            let mut inner = pages.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let displaced = pages.shed_locked(&mut inner, 1);
            assert!(inner.pages.is_empty());
            assert_eq!(inner.pages.capacity(), 0);
            assert!(inner.snapshots.is_empty());
            assert_eq!(inner.snapshots.capacity(), 0);
            assert_eq!(inner.shed_seen, 1);
            displaced
        };
        let (old_pages, old_snaps) = displaced.expect("shed returns displaced vectors");
        assert_eq!(old_pages.len(), 1);
        assert_eq!(old_snaps.len(), 1);
        drop((old_pages, old_snaps));

        {
            let mut inner = pages.inner.lock().unwrap_or_else(PoisonError::into_inner);
            assert!(pages.shed_locked(&mut inner, 1).is_none());
        }

        pages.put_for_snapshot(
            DrawnPage {
                name: Arc::from("NIFTY"),
                expiry_ymd: 20_261_229,
                drawn: now,
                body: Arc::from("<html>chain-2</html>"),
            },
            &snap,
            1,
            1,
        );
        assert!(
            pages
                .get_for_snapshot("NIFTY", 20_261_229, &snap, 1, now, 2)
                .is_none()
        );
    }

    #[test]
    fn test_wave51_snapshot_ist_day_num_and_ban_date_for_snapshot() {
        use tickvault_common::option_chain::flow::day::FlowDay;

        let dt_secs = |s: &str| {
            chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
                .expect("valid dt")
                .and_utc()
                .timestamp()
        };
        let dec31 = chrono::NaiveDate::from_ymd_opt(2026, 12, 31).expect("dec31");
        let jan01 = chrono::NaiveDate::from_ymd_opt(2027, 1, 1).expect("jan01");
        let dec31_day_num = dt_secs("2026-12-31 00:00:00").div_euclid(SECS_PER_DAY);
        let jan01_day_num = dt_secs("2027-01-01 00:00:00").div_euclid(SECS_PER_DAY);

        // 1. Winter 23:59 snapshot pictured at 00:00:02 Jan 1 carries Dec 31 minute_ist_secs.
        let mut winter_snap =
            (*empty_snapshot(dt_secs("2027-01-01 00:00:02") * NANOS_PER_SEC)).clone();
        winter_snap.minute_ist_secs = dt_secs("2026-12-31 23:59:00");
        let empty_day = FlowDay::default();
        let day_num = snapshot_ist_day_num(&winter_snap, &empty_day);
        assert_eq!(day_num, dec31_day_num);
        assert_eq!(
            ban_date_for_snapshot(day_num, dt_secs("2027-01-01 00:25:00") * NANOS_PER_SEC),
            dec31
        );

        // 2. Rollover cleared snapshot at 07:30:00 Jan 1 carries Jan 1 day * SECS_PER_DAY.
        let mut cleared_snap =
            (*empty_snapshot(dt_secs("2027-01-01 07:30:00") * NANOS_PER_SEC)).clone();
        cleared_snap.minute_ist_secs = jan01_day_num * SECS_PER_DAY;
        let cleared_day_num = snapshot_ist_day_num(&cleared_snap, &empty_day);
        assert_eq!(cleared_day_num, jan01_day_num);
        assert_eq!(
            ban_date_for_snapshot(
                cleared_day_num,
                dt_secs("2027-01-01 07:30:00") * NANOS_PER_SEC
            ),
            jan01
        );

        // 3. Synthetic snapshot with minute_ist_secs == 0 and empty FlowDay falls back to -1.
        let zero_snap = empty_snapshot(0);
        assert_eq!(snapshot_ist_day_num(&zero_snap, &empty_day), -1);
        assert_eq!(
            ban_date_for_snapshot(-1, dt_secs("2027-01-01 07:29:59") * NANOS_PER_SEC),
            dec31
        );
        assert_eq!(
            ban_date_for_snapshot(-1, dt_secs("2027-01-01 07:30:00") * NANOS_PER_SEC),
            jan01
        );

        // 4. Zero-minute snapshot falls back to FlowDay::until() when FlowDay holds Dec 31 flow.
        let mut flow_row = tickvault_common::option_chain::blank_row(
            7,
            100,
            tickvault_common::moneyness::OptionLeg::Ce,
        );
        flow_row.last_paise = Some(10_000);
        flow_row.flow = Ok(tickvault_common::option_chain::flow::FlowMinute {
            buyer: 10,
            seller: 0,
            not_known: 0,
        });
        let mut snap_with_flow = (*empty_snapshot(0)).clone();
        snap_with_flow.minute_ist_secs = dt_secs("2026-12-31 23:55:00");
        snap_with_flow.rows.push(flow_row);
        let day_with_until = FlowDay::default().with(&snap_with_flow, 8);
        assert_eq!(
            snapshot_ist_day_num(&zero_snap, &day_with_until),
            dec31_day_num
        );
        assert_eq!(
            ban_date_for_snapshot(
                snapshot_ist_day_num(&zero_snap, &day_with_until),
                dt_secs("2027-01-01 00:25:00") * NANOS_PER_SEC
            ),
            dec31
        );
    }
}
