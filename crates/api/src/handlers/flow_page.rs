//! `GET /flow` and `GET /flow/{contract}`: who started the trades of an
//! option, minute by minute, with its price.
//!
//! Drawn on the server, no script. It reads the picture and the day's minutes
//! in memory and never the database, so it works with the database down; after
//! a restart it starts again and says from when. A price is grey, with its age,
//! when its option had gone quiet (the chain page's rule). When no share has a
//! known side the counts are a dash: 0 would say that nobody bought.
//!
//! Cost a request: finding a contract is a scan of the picture's rows (about
//! 22,000 names) and its line O(minutes × log contracts), see
//! `tickvault_common::option_chain::flow::day`. The list page sorts the
//! contracts that traded today and does the second for at most [`BUSIEST`] of
//! them and two for each index. Rate limited in
//! `lib.rs` together with the chain pages.

use std::cmp::Reverse;

use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::Response;

use tickvault_common::contract_clock::DerivativeKind;
use tickvault_common::moneyness::OptionLeg;
use tickvault_common::option_chain::flow::FlowTotal;
use tickvault_common::option_chain::flow::day::{FlowDay, FlowPoint, latest_flow_day};
use tickvault_common::option_chain::{ChainRow, ChainSnapshot, latest_option_chain};

use super::plain_page::{
    PICTURE_OLD_AFTER_SECS, age, escape_html, grouped, ist_clock, ist_date, now_ist_ns, path_part,
    plain_page, rupees, signed,
};

const REFRESH_SECS: u32 = 30;
const NANOS_PER_SEC: i64 = 1_000_000_000;
const TITLE: &str = "Who started the trades";
/// Contracts on the list page, by lots traded today.
const BUSIEST: usize = 30;
const NONE_YET: &str = "<p>No numbers yet. They start a minute after the live prices do.</p>";
const HOW: &str = "<p><b>What it means.</b> A trade is started by the buyer when it happens at the \
     seller's asking price, and by the seller when it happens at the buyer's price. Dhan does not \
     send who started a trade, and tells us the price of only the newest trade at each update. \
     All the other trades, and a trade between the two prices, are <b>not known</b>. We never \
     guess them, so read these numbers as a small sample, not as every trade. A share is counted \
     in the minute we heard of it, which can be a minute after it traded.</p>";

/// `09:15 AM` of a minute's start.
fn minute_clock(ist_secs: i64) -> String {
    ist_clock(ist_secs).replacen(":00 ", " ", 1)
}

/// `3.9 of every 100 shares`, or that nothing was counted: after a restart an
/// option can have traded all morning and still have no count.
fn known_part(t: FlowTotal) -> String {
    match t.known_per_thousand() {
        None => "nothing counted yet".to_owned(),
        Some(0) if t.buyer == 0 && t.seller == 0 => "none of the shares".to_owned(),
        Some(0) => "under 0.1 of every 100 shares".to_owned(),
        Some(n) => format!("{}.{} of every 100 shares", n / 10, n % 10),
    }
}

/// Buyers, sellers and their difference, or dashes when no share has a known
/// side.
fn known_sides(t: FlowTotal) -> [String; 3] {
    if t.buyer == 0 && t.seller == 0 {
        return ["-", "-", "-"].map(str::to_owned);
    }
    // Neither is below 0, so taking one from the other cannot overflow.
    let whole = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
    [
        grouped(t.buyer),
        grouped(t.seller),
        signed(whole(t.buyer) - whole(t.seller)),
    ]
}

/// The last price and the class to show it in. An option had gone quiet when
/// its newest packet was over `old_after_secs` old as the picture was made; a
/// picture that is itself old is judged now.
fn last_price(s: &ChainSnapshot, r: &ChainRow, now_ist_ns: i64) -> (&'static str, String) {
    let judged_at = if is_picture_old(s, now_ist_ns) {
        now_ist_ns
    } else {
        s.built_ist_ns
    };
    let price = rupees(r.last_paise);
    match r.age_secs(now_ist_ns) {
        Some(secs) if r.last_paise.is_some() && r.is_old(judged_at, s.old_after_secs) => {
            ("old", format!("{price}, {} old", age(secs)))
        }
        _ => ("", price),
    }
}

const fn is_picture_old(s: &ChainSnapshot, now_ist_ns: i64) -> bool {
    now_ist_ns.saturating_sub(s.built_ist_ns) > PICTURE_OLD_AFTER_SECS * NANOS_PER_SEC
}

fn total_of(line: &[FlowPoint]) -> FlowTotal {
    let mut t = FlowTotal::default();
    for p in line {
        t.add(p.flow);
    }
    t
}

/// From when the count runs, and a warning when nothing new comes.
fn heading(s: &ChainSnapshot, day: &FlowDay, now_ist_ns: i64) -> String {
    let made = s.built_ist_ns.div_euclid(NANOS_PER_SEC);
    let since = day.since().map_or_else(
        || "not started yet".to_owned(),
        |at| format!("since {}", minute_clock(at)),
    );
    let mut out = format!(
        "<p>{}. Counting {since}, last update {}.</p>",
        ist_date(made),
        ist_clock(made)
    );
    if is_picture_old(s, now_ist_ns) {
        out.push_str(
            "<p class=\"look\">Nothing new has come for more than 2 minutes. That is normal when \
             the market is closed.</p>",
        );
    }
    if day.is_full() {
        out.push_str(
            "<p class=\"look\">The space for today is used up. Later minutes are missing.</p>",
        );
    }
    out
}

/// The at-the-money call and put of every index, nearest expiry; then the
/// contracts with the most lots traded today.
fn chosen(s: &ChainSnapshot) -> (Vec<&ChainRow>, Vec<&ChainRow>) {
    let money = s
        .groups
        .iter()
        .filter(|g| g.kind == DerivativeKind::Index)
        .filter(|g| {
            s.group_named(&g.underlying, None)
                .is_some_and(|near| near.expiry_ymd == g.expiry_ymd)
        })
        .flat_map(|g| s.rows_of(g))
        .filter(|r| r.steps_from_money == Some(0))
        .collect();
    let lots = |r: &ChainRow| {
        let lot = r.lot.filter(|l| *l > 0)?;
        r.day_volume.map(|v| v / lot).filter(|n| *n > 0)
    };
    let mut busy: Vec<(u32, &ChainRow)> =
        s.rows.iter().filter_map(|r| Some((lots(r)?, r))).collect();
    busy.sort_unstable_by_key(|(lots, r)| (Reverse(*lots), r.security_id));
    busy.truncate(BUSIEST);
    (money, busy.into_iter().map(|(_, r)| r).collect())
}

fn table(
    title: &str,
    rows: &[&ChainRow],
    s: &ChainSnapshot,
    day: &FlowDay,
    now_ist_ns: i64,
) -> String {
    let mut out = format!(
        "<h2>{title}</h2><table><tr><th>Option</th><th>Price</th><th>Shares traded today</th>\
         <th>Started by buyers</th><th>Started by sellers</th><th>Difference</th>\
         <th>Side known for</th></tr>"
    );
    for r in rows {
        let t = total_of(&day.line_of(r.security_id, r.segment));
        let (class, price) = last_price(s, r, now_ist_ns);
        let [buyers, sellers, difference] = known_sides(t);
        out.push_str(&format!(
            "<tr><td><a href=\"/flow/{}\">{}</a></td><td class=\"{class}\">{price}</td><td>{}</td>\
             <td>{buyers}</td><td>{sellers}</td><td>{difference}</td><td>{}</td></tr>",
            path_part(&r.contract),
            escape_html(&r.contract),
            r.day_volume
                .map_or_else(|| "-".to_owned(), |v| grouped(v.into())),
            known_part(t),
        ));
    }
    if rows.is_empty() {
        out.push_str("<tr><td colspan=\"7\">None yet today.</td></tr>");
    }
    out.push_str("</table>");
    out
}

fn list_html(s: &ChainSnapshot, day: &FlowDay, now_ist_ns: i64) -> String {
    let (money, busy) = chosen(s);
    format!(
        "<p><a href=\"/chain\">Option chain</a></p>{}<p>All options together: we know who \
         started the trade for {}.</p>{HOW}{}{}",
        heading(s, day, now_ist_ns),
        known_part(day.total()),
        table("Index options at the money", &money, s, day, now_ist_ns),
        table("Busiest options today", &busy, s, day, now_ist_ns),
    )
}

/// The running difference, or a dash while no share has a known side.
fn running_text(p: &FlowPoint) -> String {
    p.running.map_or_else(|| "-".to_owned(), signed)
}

/// The three drawings of one contract, one below the other on one time line.
mod chart {
    use super::{
        FlowPoint, grouped, known_sides, minute_clock, running_text, rupees, signed, total_of,
    };

    const WIDTH: f64 = 900.0;
    const LEFT: f64 = 96.0;
    const RIGHT: f64 = 884.0;
    /// Top and bottom of each drawing.
    const PRICE: (f64, f64) = (28.0, 178.0);
    const BARS: (f64, f64) = (236.0, 366.0);
    const LINE: (f64, f64) = (424.0, 554.0);
    const HEIGHT: f64 = 584.0;
    const BAR_MAX: f64 = 24.0;
    /// A short day is not stretched over the whole width.
    const LEAST_MINUTES: i64 = 30;
    const BUYER: &str = "#257de0";
    const SELLER: &str = "#f47230";
    const INK: &str = "#191919";
    const SOFT: &str = "#666";
    const GRID: &str = "#ddd";

    /// A whole number as a place on the paper; a chart needs no more.
    #[allow(clippy::cast_precision_loss)] // APPROVED: drawing only, never stored or compared.
    fn f(n: i64) -> f64 {
        n as f64
    }

    /// `v` between `low` and `high` as a height between `bottom` and `top`.
    fn height(v: i64, low: i64, high: i64, (top, bottom): (f64, f64)) -> f64 {
        let span = f(high.saturating_sub(low).max(1));
        bottom - (bottom - top) * f(v.saturating_sub(low)) / span
    }

    fn text(x: f64, y: f64, anchor: &str, colour: &str, words: &str) -> String {
        format!(
            "<text x=\"{x:.1}\" y=\"{y:.1}\" text-anchor=\"{anchor}\" fill=\"{colour}\">{words}</text>"
        )
    }

    /// A level line with its number beside it.
    fn level(y: f64, words: &str) -> String {
        format!(
            "<path d=\"M{LEFT} {y:.1}H{RIGHT}\" stroke=\"{GRID}\"/>{}",
            text(LEFT - 8.0, y + 4.0, "end", SOFT, words)
        )
    }

    /// A level line for each of `marks`, except one so near to an earlier one
    /// that their numbers would touch.
    fn levels(
        marks: &[i64],
        (low, high): (i64, i64),
        at: (f64, f64),
        words: impl Fn(i64) -> String,
    ) -> String {
        let mut drawn: Vec<f64> = Vec::with_capacity(marks.len());
        let mut out = String::new();
        for &mark in marks {
            let y = height(mark, low, high, at);
            if drawn.iter().all(|d| (d - y).abs() >= 14.0) {
                out.push_str(&level(y, &words(mark)));
                drawn.push(y);
            }
        }
        out
    }

    /// A line that stays level until the next trade, as the price itself does.
    fn steps(points: impl Iterator<Item = (f64, f64)>, end: f64) -> String {
        let mut d = String::new();
        for (x, y) in points {
            if d.is_empty() {
                d.push_str(&format!("M{x:.1} {y:.1}"));
            } else {
                d.push_str(&format!("H{x:.1}V{y:.1}"));
            }
        }
        if !d.is_empty() {
            d.push_str(&format!("H{end:.1}"));
        }
        format!("<path d=\"{d}\" fill=\"none\" stroke=\"{INK}\" stroke-width=\"2\"/>")
    }

    /// A bar from the zero line, rounded at its far end only.
    fn bar(x: f64, wide: f64, zero: f64, end: f64, colour: &str) -> String {
        let r = (wide / 2.0).min(4.0).min((zero - end).abs());
        let back = if end < zero { r } else { -r };
        format!(
            "<path d=\"M{x:.1} {zero:.1}V{:.1}Q{x:.1} {end:.1} {:.1} {end:.1}H{:.1}Q{:.1} {end:.1} \
             {:.1} {:.1}V{zero:.1}Z\" fill=\"{colour}\"/>",
            end + back,
            x + r,
            x + wide - r,
            x + wide,
            x + wide,
            end + back,
        )
    }

    /// The whole drawing. `line` is not empty. `until` is the start of the
    /// newest minute counted, traded or not. O(minutes).
    pub(super) fn svg(line: &[FlowPoint], since: i64, until: i64) -> String {
        let minute = |p: &FlowPoint| p.minute_ist_secs.saturating_sub(since) / 60;
        let minutes = (until.saturating_sub(since) / 60 + 1).clamp(LEAST_MINUTES, 1_440);
        let slot = (RIGHT - LEFT) / f(minutes);
        let left = |m: i64| LEFT + slot * f(m);
        let end = left((until.saturating_sub(since) / 60 + 1).min(minutes));
        let mut out = format!(
            "<div style=\"overflow-x:auto\"><svg viewBox=\"0 0 {WIDTH} {HEIGHT}\" role=\"img\" \
             aria-label=\"Price, shares by who started the trade, and the running difference\" \
             style=\"width:100%;min-width:640px;max-width:1100px\" font-size=\"13\">"
        );

        // The price.
        out.push_str(&text(LEFT, PRICE.0 - 12.0, "start", INK, "Price, rupees"));
        let priced = || line.iter().filter_map(|p| Some((minute(p), p.last_paise?)));
        if let (Some(low), Some(high)) = (
            priced().map(|(_, v)| v).min(),
            priced().map(|(_, v)| v).max(),
        ) {
            out.push_str(&levels(&[low, high], (low, high), PRICE, |v| {
                rupees(Some(v))
            }));
            out.push_str(&steps(
                priced().map(|(m, v)| (left(m) + slot / 2.0, height(v, low, high, PRICE))),
                end,
            ));
        }

        // Buyers up, sellers down, from one zero line and on one scale.
        let bought = |p: &FlowPoint| i64::from(p.flow.buyer);
        let sold = |p: &FlowPoint| i64::from(p.flow.seller);
        let up = line.iter().map(bought).max().unwrap_or(0);
        let down = line.iter().map(sold).max().unwrap_or(0);
        out.push_str(&text(
            LEFT,
            BARS.0 - 12.0,
            "start",
            INK,
            "Shares each minute, only those with a known side",
        ));
        for (x, colour, words) in [
            (640.0, BUYER, "started by buyers"),
            (770.0, SELLER, "started by sellers"),
        ] {
            let y = BARS.0 - 22.0;
            out.push_str(&format!(
                "<rect x=\"{:.1}\" y=\"{y:.1}\" width=\"10\" height=\"10\" rx=\"2\" fill=\"{colour}\"/>",
                x - 14.0
            ));
            out.push_str(&text(x, BARS.0 - 12.0, "start", INK, words));
        }
        let zero = height(0, -down, up, BARS);
        out.push_str(&levels(&[0, up, -down], (-down, up), BARS, |n| {
            grouped(n.unsigned_abs())
        }));
        let wide = (slot - 1.0).clamp(1.0, BAR_MAX);
        for p in line {
            let x = left(minute(p)) + (slot - wide) / 2.0;
            for (n, at, colour) in [(bought(p), bought(p), BUYER), (sold(p), -sold(p), SELLER)] {
                if n > 0 {
                    out.push_str(&bar(x, wide, zero, height(at, -down, up, BARS), colour));
                }
            }
        }

        // The running difference; 0 is always in it.
        let low = line
            .iter()
            .filter_map(|p| p.running)
            .min()
            .unwrap_or(0)
            .min(0);
        let high = line
            .iter()
            .filter_map(|p| p.running)
            .max()
            .unwrap_or(0)
            .max(0);
        out.push_str(&text(
            LEFT,
            LINE.0 - 12.0,
            "start",
            INK,
            "Running difference: buyers less sellers, only shares with a known side",
        ));
        out.push_str(&levels(&[0, low, high], (low, high), LINE, signed));
        out.push_str(&steps(
            line.iter().filter_map(|p| {
                Some((
                    left(minute(p)) + slot / 2.0,
                    height(p.running?, low, high, LINE),
                ))
            }),
            end,
        ));

        // The time, below everything.
        let every = [5, 15, 30, 60, 120, 240]
            .into_iter()
            .find(|e| minutes / e <= 8)
            .unwrap_or(240);
        let first = (since / 60).rem_euclid(every);
        for m in (0..minutes).filter(|m| (first + m) % every == 0) {
            out.push_str(&text(
                left(m),
                HEIGHT - 8.0,
                "middle",
                SOFT,
                &minute_clock(since + m * 60),
            ));
        }

        // Pointing at a minute shows its numbers.
        for p in line {
            let [buyers, sellers, _] = known_sides(total_of(std::slice::from_ref(p)));
            out.push_str(&format!(
                "<rect x=\"{:.1}\" y=\"{}\" width=\"{slot:.1}\" height=\"{}\" fill=\"transparent\">\
                 <title>{}: price {}, buyers {buyers}, sellers {sellers}, not known {}, running {}\
                 </title></rect>",
                left(minute(p)),
                PRICE.0,
                LINE.1 - PRICE.0,
                minute_clock(p.minute_ist_secs),
                rupees(p.last_paise),
                grouped(p.flow.not_known.into()),
                running_text(p),
            ));
        }
        out.push_str("</svg></div>");
        out
    }
}

fn contract_html(s: &ChainSnapshot, r: &ChainRow, day: &FlowDay, now_ist_ns: i64) -> String {
    let line = day.line_of(r.security_id, r.segment);
    let side = match r.leg {
        OptionLeg::Ce => "Call",
        OptionLeg::Pe => "Put",
    };
    let (class, price) = last_price(s, r, now_ist_ns);
    let mut out = format!(
        "<p><a href=\"/flow\">All options</a></p>{}<p>{side} at {}. Last price \
         <span class=\"{class}\">{price}</span>.</p>",
        heading(s, day, now_ist_ns),
        rupees(Some(r.strike_paise)),
    );
    let (false, Some(since), Some(until)) = (line.is_empty(), day.since(), day.until()) else {
        let why = if r.watched {
            "No trade has been counted for this option yet."
        } else {
            "We do not listen to this option, so there is nothing to show."
        };
        out.push_str(&format!("<p>{why}</p>{HOW}"));
        return out;
    };
    let t = total_of(&line);
    let [buyers, sellers, difference] = known_sides(t);
    out.push_str("<table>");
    for (what, number) in [
        ("Shares started by buyers", buyers),
        ("Shares started by sellers", sellers),
        ("Difference", difference),
        ("Not known", grouped(t.not_known)),
        ("Side known for", known_part(t)),
    ] {
        out.push_str(&format!("<tr><td>{what}</td><td>{number}</td></tr>"));
    }
    out.push_str("</table><p></p>");
    out.push_str(&chart::svg(&line, since, until));
    out.push_str(HOW);
    out.push_str(
        "<details><summary>Every minute as a table</summary><table><tr><th>Minute</th>\
         <th>Price</th><th>Started by buyers</th><th>Started by sellers</th><th>Not known</th>\
         <th>Running difference</th></tr>",
    );
    for p in line.iter().rev() {
        let [buyers, sellers, _] = known_sides(total_of(std::slice::from_ref(p)));
        out.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{buyers}</td><td>{sellers}</td><td>{}</td><td>{}</td></tr>",
            minute_clock(p.minute_ist_secs),
            rupees(p.last_paise),
            grouped(p.flow.not_known.into()),
            running_text(p),
        ));
    }
    out.push_str("</table></details>");
    out
}

/// Every contract of that name. Two ids can carry one (a strike and side listed
/// twice): both are shown, one below the other, as the chain page does. `None`
/// for a name that is not listed.
fn contracts_html(s: &ChainSnapshot, name: &str, day: &FlowDay, now_ist_ns: i64) -> Option<String> {
    let body: String = s
        .rows
        .iter()
        .filter(|r| *r.contract == *name)
        .map(|r| contract_html(s, r, day, now_ist_ns))
        .collect();
    (!body.is_empty()).then_some(body)
}

/// The index options at the money and the busiest contracts.
// TEST-EXEMPT: covered by test_flow_pages_answer_before_the_first_picture (tests/route_coverage.rs).
pub async fn flow_list() -> Response {
    let body = match (latest_option_chain(), latest_flow_day()) {
        (Some(s), Some(day)) => list_html(&s, &day, now_ist_ns()),
        _ => NONE_YET.to_owned(),
    };
    plain_page(StatusCode::OK, TITLE, REFRESH_SECS, &body)
}

/// One contract, by tickvault's own name. 404 for a name that is not listed.
// TEST-EXEMPT: covered by test_flow_pages_answer_before_the_first_picture (tests/route_coverage.rs).
pub async fn flow_of(Path(contract): Path<String>) -> Response {
    let (picture, day) = (latest_option_chain(), latest_flow_day());
    let found = picture
        .as_deref()
        .zip(day.as_deref())
        .and_then(|(s, d)| contracts_html(s, &contract, d, now_ist_ns()));
    match found {
        Some(body) => plain_page(StatusCode::OK, &contract, REFRESH_SECS, &body),
        None => plain_page(
            StatusCode::NOT_FOUND,
            TITLE,
            REFRESH_SECS,
            "<p>There is no option under that name now. <a href=\"/flow\">All options</a></p>",
        ),
    }
}

#[cfg(test)]
#[path = "flow_page_tests.rs"]
mod tests;
