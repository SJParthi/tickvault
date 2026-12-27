//! `GET /flow` and `GET /flow/{contract}`: who started the trades of an
//! option, minute by minute, with its price.
//!
//! Drawn on the server, no script. It reads the picture and the day's minutes
//! in memory and never the database, so it works with the database down; after
//! a restart it starts again and says from when. A price is grey, with its age,
//! when its option had gone quiet (the chain page's rule). When no share has a
//! known side the counts are a dash: 0 would say that nobody bought.
//!
//! Cost a request: finding a contract is O(1) via a cached contract-name
//! index keyed by snapshot identity (built once per published snapshot,
//! cleared on memory-watchdog shed), and its line O(minutes × log contracts),
//! see `tickvault_common::option_chain::flow::day`. Rendered pages are drawn
//! on the blocking pool and kept in a bounded TTL cache (32 entries, 3 s TTL,
//! cleared immediately on memory pressure). Rate limited in `lib.rs` together
//! with the chain pages.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::Response;

use tickvault_common::contract_clock::DerivativeKind;
use tickvault_common::moneyness::OptionLeg;
use tickvault_common::option_chain::flow::FlowTotal;
use tickvault_common::option_chain::flow::day::{FlowDay, FlowPoint};
use tickvault_common::option_chain::{ChainRow, ChainSnapshot, latest_option_chain_with_day};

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
#[cfg_attr(not(test), allow(dead_code))]
fn contracts_html(s: &ChainSnapshot, name: &str, day: &FlowDay, now_ist_ns: i64) -> Option<String> {
    let body: String = s
        .rows
        .iter()
        .filter(|r| *r.contract == *name)
        .map(|r| contract_html(s, r, day, now_ist_ns))
        .collect();
    (!body.is_empty()).then_some(body)
}

const FLOW_PAGE_KEPT_SECS: u64 = 3;
/// How long a drawn flow page is kept.
const FLOW_PAGE_KEPT_FOR: Duration = Duration::from_secs(FLOW_PAGE_KEPT_SECS);
/// Most drawn flow pages kept. Bounded to prevent memory growth.
const FLOW_PAGES_KEPT: usize = 32;

struct FlowDrawnPage {
    /// `""` for `/flow` (list), or the exact contract name for `/flow/{contract}`.
    key: Arc<str>,
    drawn: Instant,
    body: Arc<str>,
}

struct FlowSnapshotEntry {
    /// Exact snapshot allocation identity (`Weak::upgrade` + `Arc::ptr_eq`),
    /// immune to ABA reuse and equal `built_ist_ns`.
    snapshot: Weak<ChainSnapshot>,
    /// Exact flow-day allocation identity (`Weak::upgrade` + `Arc::ptr_eq`),
    /// immune to equal `day.until()` across distinct publications.
    day: Weak<FlowDay>,
    /// Publisher-owned monotonic sequence (`publish_seq` from
    /// [`latest_option_chain_with_day`]), independent of wall-clock
    /// `built_ist_ns` and reader arrival order.
    seq: u64,
}

struct FlowDrawnPagesInner {
    shed_seen: u64,
    latest_snapshot: Weak<ChainSnapshot>,
    latest_day: Weak<FlowDay>,
    latest_seq: u64,
    pages: Vec<FlowDrawnPage>,
    /// Snapshot + flow-day identity and publisher sequence paired 1:1 with `pages[i]`.
    snapshots: Vec<FlowSnapshotEntry>,
}

/// Bounded TTL cache for drawn `/flow` and `/flow/{contract}` pages. Only
/// listed contracts are cached so made-up paths take zero slots. Clears and
/// shrinks immediately when `memory_watchdog::shed_generation()` moves, and
/// evicts superseded snapshot entries on insert so stale renders never occupy
/// the 32-slot cap.
struct FlowDrawnPages {
    inner: Mutex<FlowDrawnPagesInner>,
    shed_seen: AtomicU64,
}

static FLOW_DRAWN: FlowDrawnPages = FlowDrawnPages::new_at(0);

impl FlowDrawnPages {
    const fn new_at(generation: u64) -> Self {
        Self {
            inner: Mutex::new(FlowDrawnPagesInner {
                shed_seen: generation,
                latest_snapshot: Weak::new(),
                latest_day: Weak::new(),
                latest_seq: 0,
                pages: Vec::new(),
                snapshots: Vec::new(),
            }),
            shed_seen: AtomicU64::new(generation),
        }
    }

    #[cfg(test)]
    fn new() -> Self {
        Self::new_at(tickvault_storage::memory_watchdog::shed_generation())
    }

    fn shed_locked(&self, inner: &mut FlowDrawnPagesInner, generation: u64) {
        if generation > inner.shed_seen {
            inner.pages.clear();
            inner.pages.shrink_to_fit();
            inner.snapshots.clear();
            inner.snapshots.shrink_to_fit();
            inner.latest_snapshot = Weak::new();
            inner.latest_day = Weak::new();
            inner.shed_seen = generation;
            self.shed_seen.store(generation, Ordering::Release);
        }
    }

    fn shed_if_signalled_at(&self, generation: u64) {
        if self.shed_seen.load(Ordering::Acquire) < generation {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            self.shed_locked(&mut inner, generation);
        }
    }

    fn same_pair(
        snap_weak: &Weak<ChainSnapshot>,
        day_weak: &Weak<FlowDay>,
        snapshot: &Arc<ChainSnapshot>,
        day: &Arc<FlowDay>,
    ) -> bool {
        snap_weak
            .upgrade()
            .is_some_and(|alive| Arc::ptr_eq(&alive, snapshot))
            && day_weak
                .upgrade()
                .is_some_and(|alive| Arc::ptr_eq(&alive, day))
    }

    fn get_for_snapshot(
        &self,
        key: &str,
        snapshot: &Arc<ChainSnapshot>,
        day: &Arc<FlowDay>,
        publish_seq: u64,
        now: Instant,
        generation: u64,
    ) -> Option<Arc<str>> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        self.shed_locked(&mut inner, generation);
        // Reject unsequenced or stale snapshots cleanly without mutating
        // `latest_seq` so delayed older requests can never lock out newer ones.
        if publish_seq == 0 || publish_seq < inner.latest_seq {
            return None;
        }
        if publish_seq > inner.latest_seq {
            inner.latest_seq = publish_seq;
            inner.latest_snapshot = Arc::downgrade(snapshot);
            inner.latest_day = Arc::downgrade(day);
            return None;
        }
        inner
            .pages
            .iter()
            .zip(inner.snapshots.iter())
            .find(|(p, s)| {
                *p.key == *key
                    && s.seq == publish_seq
                    && Self::same_pair(&s.snapshot, &s.day, snapshot, day)
            })
            .filter(|(p, _)| now.saturating_duration_since(p.drawn) < FLOW_PAGE_KEPT_FOR)
            .map(|(p, _)| Arc::clone(&p.body))
    }

    fn put_locked(
        inner: &mut FlowDrawnPagesInner,
        page: FlowDrawnPage,
        snapshot: &Arc<ChainSnapshot>,
        day: &Arc<FlowDay>,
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
            inner.latest_day = Arc::downgrade(day);
        } else {
            let has_live_latest =
                inner.latest_snapshot.upgrade().is_some() && inner.latest_day.upgrade().is_some();
            if has_live_latest
                && !Self::same_pair(&inner.latest_snapshot, &inner.latest_day, snapshot, day)
            {
                return;
            }
            inner.latest_snapshot = Arc::downgrade(snapshot);
            inner.latest_day = Arc::downgrade(day);
        }
        let mut idx = 0usize;
        while idx < inner.pages.len() {
            let fresh =
                page.drawn.saturating_duration_since(inner.pages[idx].drawn) < FLOW_PAGE_KEPT_FOR;
            let alive = inner.snapshots[idx].snapshot.upgrade().is_some()
                && inner.snapshots[idx].day.upgrade().is_some();
            let same_key_and_older_or_eq =
                inner.pages[idx].key == page.key && inner.snapshots[idx].seq <= publish_seq;
            let superseded_snapshot = inner.snapshots[idx].seq < publish_seq;
            if fresh && alive && !same_key_and_older_or_eq && !superseded_snapshot {
                idx += 1;
            } else {
                inner.pages.swap_remove(idx);
                inner.snapshots.swap_remove(idx);
            }
        }
        if inner.pages.len() < FLOW_PAGES_KEPT {
            inner.pages.push(page);
            inner.snapshots.push(FlowSnapshotEntry {
                snapshot: Arc::downgrade(snapshot),
                day: Arc::downgrade(day),
                seq: publish_seq,
            });
        }
    }

    fn put_for_snapshot(
        &self,
        page: FlowDrawnPage,
        snapshot: &Arc<ChainSnapshot>,
        day: &Arc<FlowDay>,
        publish_seq: u64,
        generation: u64,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        self.shed_locked(&mut inner, generation);
        if generation < inner.shed_seen {
            return;
        }
        Self::put_locked(&mut inner, page, snapshot, day, publish_seq);
    }
}

/// Row indices matching a single contract name. Keeps zero secondary heap
/// allocation for the common singleton case while still returning all rows
/// when two security IDs share a contract name.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RowIndices {
    first: usize,
    extra: Vec<usize>,
}

impl RowIndices {
    const fn single(idx: usize) -> Self {
        Self {
            first: idx,
            extra: Vec::new(),
        }
    }

    fn push(&mut self, idx: usize) {
        self.extra.push(idx);
    }

    fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        std::iter::once(self.first).chain(self.extra.iter().copied())
    }
}

struct CachedContractIndex {
    snapshot: Weak<ChainSnapshot>,
    built_ist_ns: i64,
    row_count: usize,
    map: HashMap<Arc<str>, RowIndices>,
}

struct ContractNameIndexInner {
    shed_seen: u64,
    latest_snapshot: Weak<ChainSnapshot>,
    latest_seq: u64,
    cached: Option<CachedContractIndex>,
}

/// Pre-built `HashMap<Arc<str>, RowIndices>` keyed by published snapshot
/// identity so `GET /flow/{contract}` resolves in O(1) instead of scanning all
/// ~22,000 rows per request. Cleared immediately on memory pressure, and
/// guarded by publisher-owned monotonic `publish_seq` so late stale-snapshot
/// workers never overwrite a newer snapshot's ~22k index.
struct ContractNameIndex {
    inner: Mutex<ContractNameIndexInner>,
    shed_seen: AtomicU64,
    builds: AtomicU64,
}

static CONTRACT_INDEX: ContractNameIndex = ContractNameIndex::new_at(0);

impl ContractNameIndex {
    const fn new_at(generation: u64) -> Self {
        Self {
            inner: Mutex::new(ContractNameIndexInner {
                shed_seen: generation,
                latest_snapshot: Weak::new(),
                latest_seq: 0,
                cached: None,
            }),
            shed_seen: AtomicU64::new(generation),
            builds: AtomicU64::new(0),
        }
    }

    #[cfg(test)]
    fn new() -> Self {
        Self::new_at(tickvault_storage::memory_watchdog::shed_generation())
    }

    fn shed_locked(&self, inner: &mut ContractNameIndexInner, generation: u64) {
        if generation > inner.shed_seen {
            inner.cached = None;
            inner.latest_snapshot = Weak::new();
            inner.shed_seen = generation;
            self.shed_seen.store(generation, Ordering::Release);
        }
    }

    fn shed_if_signalled_at(&self, generation: u64) {
        if self.shed_seen.load(Ordering::Acquire) < generation {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            self.shed_locked(&mut inner, generation);
        }
    }

    fn linear_lookup(snapshot: &ChainSnapshot, name: &str) -> Option<RowIndices> {
        let mut found: Option<RowIndices> = None;
        for (i, row) in snapshot.rows.iter().enumerate() {
            if *row.contract == *name {
                match &mut found {
                    Some(indices) => indices.push(i),
                    None => found = Some(RowIndices::single(i)),
                }
            }
        }
        found
    }

    fn lookup_for_snapshot(
        &self,
        snapshot: &Arc<ChainSnapshot>,
        name: &str,
        publish_seq: Option<u64>,
        generation: u64,
    ) -> Option<RowIndices> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        self.shed_locked(&mut inner, generation);
        let matches_snapshot = inner.cached.as_ref().is_some_and(|idx| {
            idx.built_ist_ns == snapshot.built_ist_ns
                && idx.row_count == snapshot.rows.len()
                && idx
                    .snapshot
                    .upgrade()
                    .is_some_and(|alive| Arc::ptr_eq(&alive, snapshot))
        });
        if matches_snapshot {
            return inner
                .cached
                .as_ref()
                .and_then(|idx| idx.map.get(name).cloned());
        }
        // Never repopulate a freshly shed index from a stale pre-shed generation,
        // and never allow a superseded/out-of-order snapshot to overwrite a newer
        // snapshot's ~22k contract index or mutate `latest_seq`.
        let Some(req_seq) = publish_seq.filter(|&seq| seq > 0) else {
            drop(inner);
            return Self::linear_lookup(snapshot, name);
        };
        let mismatched_same_seq = req_seq == inner.latest_seq
            && inner
                .latest_snapshot
                .upgrade()
                .is_some_and(|alive| !Arc::ptr_eq(&alive, snapshot));
        if generation < inner.shed_seen || req_seq < inner.latest_seq || mismatched_same_seq {
            drop(inner);
            return Self::linear_lookup(snapshot, name);
        }
        let mut map: HashMap<Arc<str>, RowIndices> = HashMap::with_capacity(snapshot.rows.len());
        for (i, row) in snapshot.rows.iter().enumerate() {
            map.entry(Arc::clone(&row.contract))
                .and_modify(|e| e.push(i))
                .or_insert_with(|| RowIndices::single(i));
        }
        self.builds.fetch_add(1, Ordering::Relaxed);
        inner.latest_seq = req_seq;
        inner.latest_snapshot = Arc::downgrade(snapshot);
        inner.cached = Some(CachedContractIndex {
            snapshot: Arc::downgrade(snapshot),
            built_ist_ns: snapshot.built_ist_ns,
            row_count: snapshot.rows.len(),
            map,
        });
        inner
            .cached
            .as_ref()
            .and_then(|idx| idx.map.get(name).cloned())
    }
}

fn contracts_html_indexed(
    index: &ContractNameIndex,
    s: &Arc<ChainSnapshot>,
    name: &str,
    day: &FlowDay,
    now_ist_ns: i64,
    publish_seq: Option<u64>,
    generation: u64,
) -> Option<String> {
    let indices = index.lookup_for_snapshot(s, name, publish_seq, generation)?;
    let body: String = indices
        .iter()
        .filter_map(|i| s.rows.get(i))
        .map(|r| contract_html(s, r, day, now_ist_ns))
        .collect();
    (!body.is_empty()).then_some(body)
}

fn flow_unavailable_page() -> Response {
    plain_page(
        StatusCode::SERVICE_UNAVAILABLE,
        TITLE,
        REFRESH_SECS,
        "<p class=\"look\">This page could not be drawn in time. It tries again by itself.</p>",
    )
}

/// The index options at the money and the busiest contracts.
// TEST-EXEMPT: covered by test_flow_pages_answer_before_the_first_picture (tests/route_coverage.rs).
pub async fn flow_list() -> Response {
    let Some((s, day, publish_seq)) = latest_option_chain_with_day() else {
        return plain_page(StatusCode::OK, TITLE, REFRESH_SECS, NONE_YET);
    };
    let generation = tickvault_storage::memory_watchdog::shed_generation();
    if let Some(body) =
        FLOW_DRAWN.get_for_snapshot("", &s, &day, publish_seq, Instant::now(), generation)
    {
        return plain_page(StatusCode::OK, TITLE, REFRESH_SECS, &body);
    }
    let rendered = crate::response_cache::run_blocking_bounded(move || {
        let gen_now = tickvault_storage::memory_watchdog::shed_generation();
        let body: Arc<str> = Arc::from(list_html(&s, &day, now_ist_ns()));
        let put_gen = tickvault_storage::memory_watchdog::shed_generation();
        if put_gen > gen_now {
            FLOW_DRAWN.shed_if_signalled_at(put_gen);
        } else if latest_option_chain_with_day()
            .is_some_and(|(_, _, latest_seq)| latest_seq == publish_seq)
        {
            FLOW_DRAWN.put_for_snapshot(
                FlowDrawnPage {
                    key: Arc::from(""),
                    drawn: Instant::now(),
                    body: Arc::clone(&body),
                },
                &s,
                &day,
                publish_seq,
                put_gen,
            );
        }
        body
    })
    .await;
    rendered.map_or_else(flow_unavailable_page, |body| {
        plain_page(StatusCode::OK, TITLE, REFRESH_SECS, &body)
    })
}

/// One contract, by tickvault's own name. 404 for a name that is not listed.
// TEST-EXEMPT: covered by test_flow_pages_answer_before_the_first_picture (tests/route_coverage.rs).
pub async fn flow_of(Path(contract): Path<String>) -> Response {
    let Some((s, day, publish_seq)) = latest_option_chain_with_day() else {
        return plain_page(
            StatusCode::NOT_FOUND,
            TITLE,
            REFRESH_SECS,
            "<p>There is no option under that name now. <a href=\"/flow\">All options</a></p>",
        );
    };
    let generation = tickvault_storage::memory_watchdog::shed_generation();
    if let Some(body) =
        FLOW_DRAWN.get_for_snapshot(&contract, &s, &day, publish_seq, Instant::now(), generation)
    {
        return plain_page(StatusCode::OK, &contract, REFRESH_SECS, &body);
    }
    let lookup_name = contract.clone();
    let rendered = crate::response_cache::run_blocking_bounded(move || {
        let gen_now = tickvault_storage::memory_watchdog::shed_generation();
        let index_seq = latest_option_chain_with_day()
            .is_some_and(|(_, _, latest_seq)| latest_seq == publish_seq)
            .then_some(publish_seq);
        let body = contracts_html_indexed(
            &CONTRACT_INDEX,
            &s,
            &lookup_name,
            &day,
            now_ist_ns(),
            index_seq,
            gen_now,
        )?;
        let body: Arc<str> = Arc::from(body);
        let put_gen = tickvault_storage::memory_watchdog::shed_generation();
        if put_gen > gen_now {
            FLOW_DRAWN.shed_if_signalled_at(put_gen);
            CONTRACT_INDEX.shed_if_signalled_at(put_gen);
        } else if latest_option_chain_with_day()
            .is_some_and(|(_, _, latest_seq)| latest_seq == publish_seq)
        {
            FLOW_DRAWN.put_for_snapshot(
                FlowDrawnPage {
                    key: Arc::from(lookup_name.as_str()),
                    drawn: Instant::now(),
                    body: Arc::clone(&body),
                },
                &s,
                &day,
                publish_seq,
                put_gen,
            );
        }
        Some(body)
    })
    .await;
    match rendered {
        Some(Some(body)) => plain_page(StatusCode::OK, &contract, REFRESH_SECS, &body),
        Some(None) => plain_page(
            StatusCode::NOT_FOUND,
            TITLE,
            REFRESH_SECS,
            "<p>There is no option under that name now. <a href=\"/flow\">All options</a></p>",
        ),
        None => flow_unavailable_page(),
    }
}

#[cfg(test)]
#[path = "flow_page_tests.rs"]
mod tests;

#[cfg(test)]
mod wave42_tests {
    use super::*;
    use tickvault_common::option_chain::blank_row;
    use tickvault_common::option_chain::flow::FlowMinute;
    use tickvault_common::option_chain::flow::day::MAX_KEPT;

    fn big_snapshot(built_ist_ns: i64, count: usize) -> Arc<ChainSnapshot> {
        let mut rows = Vec::with_capacity(count + 2);
        for i in 0..count {
            let mut r = blank_row(i as u64 + 1, 2_400_000 + (i as i64) * 50, OptionLeg::Ce);
            r.contract = Arc::from(format!("OPT-{i:05}-CE"));
            r.lot = Some(65);
            r.day_volume = Some(650);
            r.last_paise = Some(10_000);
            r.flow = Ok(FlowMinute {
                buyer: 65,
                seller: 0,
                not_known: 0,
            });
            rows.push(r);
        }
        // Two rows sharing the exact same contract name (duplicate listing).
        let mut dup_a = blank_row(99_001, 2_400_000, OptionLeg::Ce);
        dup_a.contract = Arc::from("NIFTY-DUP-CE");
        dup_a.watched = false;
        let mut dup_b = blank_row(99_002, 2_400_000, OptionLeg::Ce);
        dup_b.contract = Arc::from("NIFTY-DUP-CE");
        dup_b.lot = Some(65);
        dup_b.last_paise = Some(12_345);
        dup_b.flow = Ok(FlowMinute {
            buyer: 130,
            seller: 65,
            not_known: 0,
        });
        rows.push(dup_a);
        rows.push(dup_b);

        Arc::new(ChainSnapshot {
            minute_ist_secs: 1_798_103_700,
            built_ist_ns,
            since_ist_ns: None,
            packets_missed: 0,
            unplaced: 0,
            old_after_secs: 5,
            groups: Vec::new(),
            rows,
        })
    }

    #[test]
    fn test_wave42_flow_page_bounded_cache_and_o1_contract_lookup() {
        // 1. Bounded TTL cache: 32-entry cap, 3s TTL, overwrite, and immediate shed eviction.
        let cache = FlowDrawnPages::new();
        let start = Instant::now();
        let gen0 = cache.shed_seen.load(Ordering::Relaxed);
        let snap_1 = big_snapshot(100, 1);
        let snap_other = big_snapshot(101, 1);
        let day_1 = Arc::new(FlowDay::default().with(&snap_1, MAX_KEPT));
        let day_other = Arc::new(FlowDay::default().with(&snap_other, MAX_KEPT));
        let mk = |key: &str, drawn: Instant, body: &str| FlowDrawnPage {
            key: Arc::from(key),
            drawn,
            body: Arc::from(body),
        };

        let seq1 = 1u64;
        assert!(
            cache
                .get_for_snapshot("NIFTY-A", &snap_1, &day_1, seq1, start, gen0)
                .is_none()
        );
        cache.put_for_snapshot(mk("NIFTY-A", start, "body-a"), &snap_1, &day_1, seq1, gen0);
        assert_eq!(
            cache
                .get_for_snapshot("NIFTY-A", &snap_1, &day_1, seq1, start, gen0)
                .as_deref(),
            Some("body-a")
        );
        // Different snapshot or FlowDay misses immediately.
        assert!(
            cache
                .get_for_snapshot("NIFTY-A", &snap_other, &day_1, seq1, start, gen0)
                .is_none()
        );
        assert!(
            cache
                .get_for_snapshot("NIFTY-A", &snap_1, &day_other, seq1, start, gen0)
                .is_none()
        );
        // Expired at TTL boundary (3s) misses.
        assert!(
            cache
                .get_for_snapshot(
                    "NIFTY-A",
                    &snap_1,
                    &day_1,
                    seq1,
                    start + FLOW_PAGE_KEPT_FOR,
                    gen0
                )
                .is_none()
        );
        // Overwriting same key replaces in place without growing count.
        let seq_cur = 2u64;
        assert!(
            cache
                .get_for_snapshot("NIFTY-A", &snap_other, &day_other, seq_cur, start, gen0)
                .is_none()
        );
        cache.put_for_snapshot(
            mk("NIFTY-A", start, "body-a2"),
            &snap_other,
            &day_other,
            seq_cur,
            gen0,
        );
        assert_eq!(
            cache
                .get_for_snapshot("NIFTY-A", &snap_other, &day_other, seq_cur, start, gen0)
                .as_deref(),
            Some("body-a2")
        );
        // Cap strictly enforced at FLOW_PAGES_KEPT (32).
        for i in 0..200 {
            cache.put_for_snapshot(
                mk(&format!("K-{i}"), start, "x"),
                &snap_other,
                &day_other,
                seq_cur,
                gen0,
            );
        }
        assert_eq!(
            cache
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pages
                .len(),
            FLOW_PAGES_KEPT
        );
        // Advancing memory_watchdog shed_generation clears and shrinks immediately.
        let gen1 = gen0.wrapping_add(1);
        let after_shed =
            cache.get_for_snapshot("NIFTY-A", &snap_other, &day_other, seq_cur, start, gen1);
        assert!(after_shed.is_none());
        assert_eq!(
            cache
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pages
                .len(),
            0
        );
        // Subsequent insert under gen1 works normally with the same publish_seq.
        cache.put_for_snapshot(
            mk("NIFTY-B", start, "body-b"),
            &snap_other,
            &day_other,
            seq_cur,
            gen1,
        );
        assert_eq!(
            cache
                .get_for_snapshot("NIFTY-B", &snap_other, &day_other, seq_cur, start, gen1)
                .as_deref(),
            Some("body-b")
        );

        // 2. Pre-built O(1) contract index: builds ONCE for a 22,000-row snapshot,
        // handles duplicate contract names, unknown names, snapshot rollover, and shed.
        let index = ContractNameIndex::new();
        let idx_gen0 = index.shed_seen.load(Ordering::Relaxed);
        let snap_a = big_snapshot(1_798_103_762_000_000_000, 22_000);
        let day_a = FlowDay::default().with(&snap_a, MAX_KEPT);

        assert_eq!(index.builds.load(Ordering::Relaxed), 0);
        // Many lookups against the same snapshot trigger exactly ONE index build.
        for probe in [
            "OPT-00000-CE",
            "OPT-11000-CE",
            "OPT-21999-CE",
            "MISSING-OPT",
        ] {
            let res = index.lookup_for_snapshot(&snap_a, probe, Some(1), idx_gen0);
            if probe == "MISSING-OPT" {
                assert!(res.is_none());
            } else {
                assert!(res.is_some(), "expected {probe} in index");
            }
        }
        assert_eq!(
            index.builds.load(Ordering::Relaxed),
            1,
            "index must build once per snapshot and serve all lookups in O(1)"
        );

        // Duplicate contract name returns BOTH row indices and matches linear contracts_html.
        let dup_indices = index
            .lookup_for_snapshot(&snap_a, "NIFTY-DUP-CE", Some(1), idx_gen0)
            .expect("duplicate contract indexed");
        let collected: Vec<usize> = dup_indices.iter().collect();
        assert_eq!(collected, vec![22_000, 22_001]);
        let indexed_html = contracts_html_indexed(
            &index,
            &snap_a,
            "NIFTY-DUP-CE",
            &day_a,
            snap_a.built_ist_ns,
            Some(1),
            idx_gen0,
        )
        .expect("indexed html");
        let linear_html =
            contracts_html(&snap_a, "NIFTY-DUP-CE", &day_a, snap_a.built_ist_ns).expect("linear");
        assert_eq!(indexed_html, linear_html);
        assert_eq!(index.builds.load(Ordering::Relaxed), 1);

        // New snapshot identity triggers exactly one rebuild.
        let snap_b = big_snapshot(1_798_103_822_000_000_000, 100);
        assert!(
            index
                .lookup_for_snapshot(&snap_b, "OPT-00050-CE", Some(2), idx_gen0)
                .is_some()
        );
        assert!(
            index
                .lookup_for_snapshot(&snap_b, "OPT-21999-CE", Some(2), idx_gen0)
                .is_none()
        );
        assert_eq!(index.builds.load(Ordering::Relaxed), 2);

        // Shed generation signal immediately drops the cached HashMap and rebuilds lazily.
        let idx_gen1 = idx_gen0.wrapping_add(1);
        index.shed_if_signalled_at(idx_gen1);
        assert!(
            index
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .cached
                .is_none()
        );
        assert!(
            index
                .lookup_for_snapshot(&snap_b, "OPT-00050-CE", Some(2), idx_gen1)
                .is_some()
        );
        assert_eq!(index.builds.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn test_wave42_monotonic_shed_seen_never_rewinds_or_inserts_stale_html() {
        let cache = FlowDrawnPages::new();
        let now = Instant::now();
        let gen0 = cache.shed_seen.load(Ordering::Acquire);
        let gen2 = gen0.saturating_add(2);
        let gen1 = gen0.saturating_add(1);
        let snap = big_snapshot(100, 1);
        let day = Arc::new(FlowDay::default().with(&snap, MAX_KEPT));
        let mk = |key: &str, body: &str| FlowDrawnPage {
            key: Arc::from(key),
            drawn: now,
            body: Arc::from(body),
        };

        // Advance cache to gen2 and store a post-shed entry.
        let seq = 1u64;
        assert!(
            cache
                .get_for_snapshot("FRESH", &snap, &day, seq, now, gen2)
                .is_none()
        );
        cache.put_for_snapshot(mk("FRESH", "fresh-html"), &snap, &day, seq, gen2);
        assert_eq!(cache.shed_seen.load(Ordering::Acquire), gen2);
        assert_eq!(
            cache
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .shed_seen,
            gen2
        );

        // An older generation (gen1 < gen2) MUST NOT rewind shed_seen, MUST NOT clear
        // the fresh gen2 entry, and MUST NOT insert stale pre-shed HTML.
        cache.shed_if_signalled_at(gen1);
        assert_eq!(cache.shed_seen.load(Ordering::Acquire), gen2);
        assert_eq!(
            cache
                .get_for_snapshot("FRESH", &snap, &day, seq, now, gen1)
                .as_deref(),
            Some("fresh-html")
        );
        cache.put_for_snapshot(mk("STALE", "stale-pre-shed-html"), &snap, &day, seq, gen1);
        assert!(
            cache
                .get_for_snapshot("STALE", &snap, &day, seq, now, gen2)
                .is_none(),
            "stale pre-shed put_for_snapshot must never insert HTML after a newer shed generation"
        );
        assert_eq!(cache.shed_seen.load(Ordering::Acquire), gen2);
        assert_eq!(
            cache
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .shed_seen,
            gen2
        );

        // After a gen3 shed clears the cache, a stale gen2 put leaves the cache empty.
        let gen3 = gen2.saturating_add(1);
        cache.shed_if_signalled_at(gen3);
        cache.put_for_snapshot(mk("PRE-SHED", "must-drop"), &snap, &day, seq, gen2);
        assert_eq!(
            cache
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pages
                .len(),
            0
        );
        assert_eq!(cache.shed_seen.load(Ordering::Acquire), gen3);

        // ContractNameIndex: older generation never rewinds shed_seen and never
        // repopulates the cleared HashMap after a newer shed, yet still resolves rows.
        let index = ContractNameIndex::new();
        let idx_gen0 = index.shed_seen.load(Ordering::Acquire);
        let idx_gen2 = idx_gen0.saturating_add(2);
        let idx_gen1 = idx_gen0.saturating_add(1);
        let snap = big_snapshot(1_798_103_822_000_000_000, 10);
        index.shed_if_signalled_at(idx_gen2);
        index.shed_if_signalled_at(idx_gen1);
        assert_eq!(index.shed_seen.load(Ordering::Acquire), idx_gen2);
        assert_eq!(
            index
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .shed_seen,
            idx_gen2
        );
        let found = index
            .lookup_for_snapshot(&snap, "NIFTY-DUP-CE", Some(1), idx_gen1)
            .expect("stale-generation lookup still serves accurate rows");
        assert_eq!(found.iter().collect::<Vec<_>>(), vec![10, 11]);
        assert!(
            index
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .cached
                .is_none(),
            "stale pre-shed lookup must not repopulate cleared HashMap cache"
        );
        assert_eq!(index.builds.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_wave44_flow_page_snapshot_identity_eviction_and_contract_index_monotonic_guard() {
        let cache = FlowDrawnPages::new_at(0);
        let now = Instant::now();
        let snap1 = big_snapshot(2_000, 4);
        let snap2 = big_snapshot(3_000, 4);
        let day1 = Arc::new(FlowDay::default().with(&snap1, MAX_KEPT));
        let day2 = Arc::new(FlowDay::default().with(&snap2, MAX_KEPT));

        // 1. Fill all 32 slots with snap1/day1 renders (publish_seq = 1).
        let seq1 = 1u64;
        assert!(
            cache
                .get_for_snapshot("K-0", &snap1, &day1, seq1, now, 0)
                .is_none()
        );
        for i in 0..FLOW_PAGES_KEPT {
            cache.put_for_snapshot(
                FlowDrawnPage {
                    key: Arc::from(format!("K-{i}")),
                    drawn: now,
                    body: Arc::from(format!("snap1-{i}")),
                },
                &snap1,
                &day1,
                seq1,
                0,
            );
        }
        assert_eq!(
            cache
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pages
                .len(),
            FLOW_PAGES_KEPT
        );

        // 2. Newer snapshot (snap2/day2, publish_seq = 2) misses immediately AND evicts
        //    all 32 superseded snap1 entries on insert so stale renders never block the cap.
        let seq2 = 2u64;
        assert!(
            cache
                .get_for_snapshot("FRESH-SNAP2", &snap2, &day2, seq2, now, 0)
                .is_none()
        );
        cache.put_for_snapshot(
            FlowDrawnPage {
                key: Arc::from("FRESH-SNAP2"),
                drawn: now,
                body: Arc::from("snap2-body"),
            },
            &snap2,
            &day2,
            seq2,
            0,
        );
        assert_eq!(
            cache
                .get_for_snapshot("FRESH-SNAP2", &snap2, &day2, seq2, now, 0)
                .as_deref(),
            Some("snap2-body")
        );
        {
            let inner = cache.inner.lock().unwrap_or_else(PoisonError::into_inner);
            assert_eq!(inner.pages.len(), 1);
            assert_eq!(inner.snapshots.len(), 1);
        }

        // 3. Out-of-order late write from older snap1/day1 (seq1 < seq2) is ignored
        //    and cannot clobber or co-exist with snap2/day2.
        cache.put_for_snapshot(
            FlowDrawnPage {
                key: Arc::from("FRESH-SNAP2"),
                drawn: now,
                body: Arc::from("late-stale"),
            },
            &snap1,
            &day1,
            seq1,
            0,
        );
        assert_eq!(
            cache
                .get_for_snapshot("FRESH-SNAP2", &snap2, &day2, seq2, now, 0)
                .as_deref(),
            Some("snap2-body")
        );

        // 4. Backward NTP step (`built_ist_ns` drops 3_000 -> 500) still caches cleanly
        //    because ordering uses publisher-owned monotonic `publish_seq`.
        let snap_ntp_back = big_snapshot(500, 4);
        let day_ntp_back = Arc::new(FlowDay::default().with(&snap_ntp_back, MAX_KEPT));
        let seq_ntp = 3u64;
        assert!(
            cache
                .get_for_snapshot(
                    "FRESH-SNAP2",
                    &snap_ntp_back,
                    &day_ntp_back,
                    seq_ntp,
                    now,
                    0
                )
                .is_none()
        );
        cache.put_for_snapshot(
            FlowDrawnPage {
                key: Arc::from("FRESH-SNAP2"),
                drawn: now,
                body: Arc::from("ntp-back-body"),
            },
            &snap_ntp_back,
            &day_ntp_back,
            seq_ntp,
            0,
        );
        assert_eq!(
            cache
                .get_for_snapshot(
                    "FRESH-SNAP2",
                    &snap_ntp_back,
                    &day_ntp_back,
                    seq_ntp,
                    now,
                    0
                )
                .as_deref(),
            Some("ntp-back-body")
        );

        // 5. Distinct snapshots or FlowDays with equal `built_ist_ns == 0` / equal `until()`
        //    never collide.
        let snap_zero_a = big_snapshot(0, 4);
        let snap_zero_b = big_snapshot(0, 4);
        let day_zero_a = Arc::new(FlowDay::default());
        let day_zero_b = Arc::new(FlowDay::default());
        let seq_za = 4u64;
        assert!(
            cache
                .get_for_snapshot("Z", &snap_zero_a, &day_zero_a, seq_za, now, 0)
                .is_none()
        );
        cache.put_for_snapshot(
            FlowDrawnPage {
                key: Arc::from("Z"),
                drawn: now,
                body: Arc::from("za"),
            },
            &snap_zero_a,
            &day_zero_a,
            seq_za,
            0,
        );
        assert!(
            cache
                .get_for_snapshot("Z", &snap_zero_b, &day_zero_a, seq_za, now, 0)
                .is_none(),
            "distinct ChainSnapshot with equal built_ist_ns==0 must miss"
        );
        assert!(
            cache
                .get_for_snapshot("Z", &snap_zero_a, &day_zero_b, seq_za, now, 0)
                .is_none(),
            "distinct FlowDay with equal until()==None must miss"
        );

        // 6. ContractNameIndex: late stale snapshot (lower seq OR seq=None) must NEVER
        //    overwrite a newer snapshot's ~22k index, yet still returns accurate rows.
        let index = ContractNameIndex::new_at(0);
        let idx_snap_old = big_snapshot(2_000, 10);
        let idx_snap_new = big_snapshot(3_000, 15);
        assert!(
            index
                .lookup_for_snapshot(&idx_snap_new, "OPT-00014-CE", Some(2), 0)
                .is_some()
        );
        assert_eq!(index.builds.load(Ordering::Relaxed), 1);

        // Stale lower-seq lookup falls back to linear scan without overwriting idx_snap_new.
        let old_res = index
            .lookup_for_snapshot(&idx_snap_old, "OPT-00009-CE", Some(1), 0)
            .expect("stale lower-seq lookup still serves accurate rows");
        assert_eq!(old_res.iter().collect::<Vec<_>>(), vec![9]);
        assert_eq!(
            index.builds.load(Ordering::Relaxed),
            1,
            "stale lower-seq snapshot must not rebuild/overwrite newer index"
        );

        // Stale seq=None lookup (failed publish_seq re-check) also never overwrites idx_snap_new.
        let none_seq_res = index
            .lookup_for_snapshot(&idx_snap_old, "NIFTY-DUP-CE", None, 0)
            .expect("seq=None lookup still serves accurate rows");
        assert_eq!(none_seq_res.iter().collect::<Vec<_>>(), vec![10, 11]);
        assert_eq!(index.builds.load(Ordering::Relaxed), 1);

        // Same-seq mismatched snapshot also refuses to overwrite newer index.
        let older_ts_res = index
            .lookup_for_snapshot(&idx_snap_old, "OPT-00000-CE", Some(2), 0)
            .expect("mismatched same-seq lookup still resolves");
        assert_eq!(older_ts_res.iter().collect::<Vec<_>>(), vec![0]);
        assert_eq!(index.builds.load(Ordering::Relaxed), 1);

        // Confirm idx_snap_new is STILL cached in O(1) with zero extra rebuilds.
        assert!(
            index
                .lookup_for_snapshot(&idx_snap_new, "OPT-00014-CE", Some(2), 0)
                .is_some()
        );
        assert_eq!(index.builds.load(Ordering::Relaxed), 1);

        // Backward NTP step with higher monotonic seq cleanly installs the newer snapshot.
        assert!(
            index
                .lookup_for_snapshot(&snap_ntp_back, "OPT-00003-CE", Some(3), 0)
                .is_some()
        );
        assert_eq!(index.builds.load(Ordering::Relaxed), 2);
        assert!(
            index
                .lookup_for_snapshot(&snap_ntp_back, "OPT-00003-CE", Some(3), 0)
                .is_some()
        );
        assert_eq!(index.builds.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn test_wave44_out_of_order_delayed_request_never_locks_out_flow_drawn() {
        let now = Instant::now();
        let s1 = big_snapshot(1_000, 4);
        let s2 = big_snapshot(2_000, 4);
        let d1 = Arc::new(FlowDay::default().with(&s1, MAX_KEPT));
        let d2 = Arc::new(FlowDay::default().with(&s2, MAX_KEPT));
        let mk = |key: &str, body: &str| FlowDrawnPage {
            key: Arc::from(key),
            drawn: now,
            body: Arc::from(body),
        };

        // Scenario A: (S2, D2, seq=2) arrives and caches first; then a delayed
        // request carrying (S1, D1, seq=1) calls BOTH get_for_snapshot and
        // put_for_snapshot. `latest_seq` MUST stay 2 and (S2, D2, seq=2) MUST
        // continue hitting and inserting without ever being locked out.
        let cache = FlowDrawnPages::new_at(0);
        assert!(cache.get_for_snapshot("K1", &s2, &d2, 2, now, 0).is_none());
        cache.put_for_snapshot(mk("K1", "s2-k1"), &s2, &d2, 2, 0);
        assert_eq!(
            cache.get_for_snapshot("K1", &s2, &d2, 2, now, 0).as_deref(),
            Some("s2-k1")
        );

        // Delayed request for (S1, D1, seq=1) arrives AFTER (S2, D2, seq=2).
        assert!(cache.get_for_snapshot("K1", &s1, &d1, 1, now, 0).is_none());
        assert_eq!(
            cache
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .latest_seq,
            2,
            "delayed seq=1 get_for_snapshot must never advance or mutate latest_seq"
        );
        cache.put_for_snapshot(mk("K1", "stale-s1-k1"), &s1, &d1, 1, 0);
        assert_eq!(
            cache
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .latest_seq,
            2,
            "delayed seq=1 put_for_snapshot must never mutate latest_seq"
        );

        // (S2, D2, seq=2) MUST NOT be locked out: existing key still hits and
        // new keys for (S2, D2, seq=2) cache cleanly.
        assert_eq!(
            cache.get_for_snapshot("K1", &s2, &d2, 2, now, 0).as_deref(),
            Some("s2-k1")
        );
        cache.put_for_snapshot(mk("K2", "s2-k2"), &s2, &d2, 2, 0);
        assert_eq!(
            cache.get_for_snapshot("K2", &s2, &d2, 2, now, 0).as_deref(),
            Some("s2-k2")
        );

        // Scenario B: (S2, D2, seq=2) calls get_for_snapshot before finishing
        // its render; delayed (S1, D1, seq=1) attempts get + put while S2 is in
        // flight. Stale S1 is rejected and S2's subsequent put succeeds.
        let cache_b = FlowDrawnPages::new_at(0);
        assert!(
            cache_b
                .get_for_snapshot("K1", &s2, &d2, 2, now, 0)
                .is_none()
        );
        assert!(
            cache_b
                .get_for_snapshot("K1", &s1, &d1, 1, now, 0)
                .is_none()
        );
        cache_b.put_for_snapshot(mk("K1", "stale-s1"), &s1, &d1, 1, 0);
        {
            let inner = cache_b.inner.lock().unwrap_or_else(PoisonError::into_inner);
            assert_eq!(inner.latest_seq, 2);
            assert!(
                inner.pages.is_empty(),
                "stale seq=1 must not populate cache"
            );
        }
        cache_b.put_for_snapshot(mk("K1", "fresh-s2"), &s2, &d2, 2, 0);
        assert_eq!(
            cache_b
                .get_for_snapshot("K1", &s2, &d2, 2, now, 0)
                .as_deref(),
            Some("fresh-s2")
        );
        assert_eq!(
            flow_unavailable_page().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
}
