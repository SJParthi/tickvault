//! What can only be known once the market has opened its doors: which option
//! contracts we listen to and whether prices arrive. Read from the newest
//! option chain picture; O(contracts) a look.

use std::collections::BTreeMap;

use tickvault_common::option_chain::{ChainSnapshot, latest_option_chain};
use tickvault_common::premarket::{LineState, MorningLine};
use tickvault_common::trading_calendar::TradingCalendar;

use super::{Morning, SECS_PER_DAY, clock, line, some_names};
use crate::expiry_scope_check::ymd_of;

/// 09:00 IST: a trading day's first prices.
const DOORS_OPEN_SECS_OF_DAY: i64 = 9 * 3_600;
/// This long after that the contracts are chosen and most prices are in: 09:10.
const KNOWN_AFTER_SECS: i64 = 600;
/// A share with no trade before the open gets its price in the first minute
/// after it: 09:16. Until then a missing one is not a fault.
const ALL_IN_AFTER_SECS: i64 = 960;
/// 15:30 IST: nothing new is due after a trading day's close.
const DOORS_CLOSE_SECS_OF_DAY: i64 = 15 * 3_600 + 30 * 60;
/// From 09:18 on a new picture comes every minute, because options trade; an
/// older one than [`PICTURE_MAX_AGE_SECS`] then means that prices stopped.
const PICTURE_DUE_AFTER_SECS: i64 = 1_080;
const PICTURE_MAX_AGE_SECS: i64 = 300;

const LISTENING: &str = "Contracts we listen to";
const PRICES: &str = "Prices arriving";

/// The two lines.
#[must_use]
pub fn lines(morning: &Morning) -> Vec<MorningLine> {
    if !morning.config.option_chain.enabled {
        return not_known("The option chain, which this is read from, is switched off.");
    }
    from_chain(
        latest_option_chain().as_deref(),
        morning,
        doors(&morning.calendar, morning.day),
    )
}

fn not_known(why: &str) -> Vec<MorningLine> {
    vec![
        MorningLine::not_known(LISTENING, why),
        MorningLine::not_known(PRICES, why),
    ]
}

/// When the first and the last prices of `day` are due, seconds of the IST day.
fn doors(calendar: &TradingCalendar, day: chrono::NaiveDate) -> Option<(i64, i64)> {
    if calendar.is_trading_day(day) {
        return Some((DOORS_OPEN_SECS_OF_DAY, DOORS_CLOSE_SECS_OF_DAY));
    }
    calendar
        .muhurat_session_secs(day)
        .map(|(start, end)| (i64::from(start), i64::from(end)))
}

fn from_chain(
    chain: Option<&ChainSnapshot>,
    morning: &Morning,
    doors: Option<(i64, i64)>,
) -> Vec<MorningLine> {
    let Some((open, close)) = doors else {
        return not_known("The opening time of today's session is not known.");
    };
    let midnight = morning.now_ist_secs - morning.now_ist_secs.rem_euclid(SECS_PER_DAY);
    let since_open = morning.now_ist_secs - midnight - open;
    if since_open < KNOWN_AFTER_SECS {
        return not_known("Known ten minutes after the first prices of the day.");
    }
    let Some(chain) = chain.filter(|c| c.minute_ist_secs >= midnight) else {
        let mut out = not_known("No picture of today's option chain has been made yet.");
        if since_open >= PICTURE_DUE_AFTER_SECS {
            out[1] = line(
                PRICES,
                LineState::NeedsLook,
                "No option price has come in today since the program started.",
            );
        }
        return out;
    };
    let mut out = vec![
        listening_line(chain, ymd_of(morning.day)),
        prices_line(chain, since_open >= ALL_IN_AFTER_SECS),
    ];
    // With nothing arriving no new picture is made, and the last one would
    // keep saying that all is well.
    let due = morning.now_ist_secs.min(midnight + close) - PICTURE_MAX_AGE_SECS;
    if since_open >= PICTURE_DUE_AFTER_SECS {
        let last_spot = chain.groups.iter().filter_map(|g| g.spot_trade_ist_secs);
        let last_spot = last_spot.max();
        if chain.minute_ist_secs < due {
            let last = clock(chain.minute_ist_secs);
            out[0] = MorningLine::not_known(
                LISTENING,
                &format!("The newest picture of the option chain is of {last}."),
            );
            out[1] = line(
                PRICES,
                LineState::NeedsLook,
                format!("No option price has come in since {last}."),
            );
        } else if let Some(at) = last_spot.filter(|at| *at < due) {
            out[1] = line(
                PRICES,
                LineState::NeedsLook,
                format!("No share or index has a newer price than {}.", clock(at)),
            );
        }
    }
    out
}

fn listening_line(chain: &ChainSnapshot, today_ymd: u32) -> MorningLine {
    let watched = || chain.rows.iter().filter(|r| r.watched);
    let count = watched().count();
    let ended = watched().filter(|r| r.expiry_ymd < today_ymd).count();
    let no_lot = watched().filter(|r| r.lot.is_none()).count();
    let lot_in_doubt = watched().filter(|r| r.lot_in_doubt).count();
    let unplaced = usize::try_from(chain.unplaced).unwrap_or(usize::MAX);
    let faults = [
        (ended, "have already ended"),
        (no_lot, "have no lot size"),
        (lot_in_doubt, "have a lot size that did not fit past trades"),
        (unplaced, "are not in today's contract file"),
    ];
    let good = count > 0 && faults.iter().all(|(n, _)| *n == 0);
    let mut out = line(
        LISTENING,
        if good {
            LineState::Good
        } else {
            LineState::NeedsLook
        },
        format!("{count} option contracts."),
    );
    out.details = faults
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| format!("{n} {what}."))
        .collect();
    out
}

fn prices_line(chain: &ChainSnapshot, all_should_be_in: bool) -> MorningLine {
    let mut priced: BTreeMap<&str, bool> = BTreeMap::new();
    for g in &chain.groups {
        *priced.entry(&g.underlying).or_default() |= g.spot_paise.is_some();
    }
    let missing: Vec<&str> = priced
        .iter()
        .filter(|(_, has)| !**has)
        .map(|(name, _)| *name)
        .collect();
    let got = priced.len() - missing.len();
    let state = if got == 0 {
        LineState::NeedsLook
    } else if missing.is_empty() {
        LineState::Good
    } else if all_should_be_in {
        LineState::NeedsLook
    } else {
        LineState::NotKnown
    };
    let mut out = line(
        PRICES,
        state,
        format!(
            "{got} of {} shares and indices have a price today.",
            priced.len()
        ),
    );
    if !missing.is_empty() {
        out.details
            .push(format!("No price: {}", some_names(&missing)));
    }
    let heard = chain
        .rows
        .iter()
        .filter(|r| r.watched && r.updated_ist_ns.is_some())
        .count();
    out.details
        .push(format!("{heard} option contracts have sent an update."));
    out
}

#[cfg(test)]
#[path = "live_tests.rs"]
mod tests;
