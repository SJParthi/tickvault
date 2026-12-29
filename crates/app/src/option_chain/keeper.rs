//! The newest reading of every option, and the picture made from them.
//!
//! One owner, the `tv-option-chain` thread; no lock. A packet costs one hash
//! probe and a few stores, O(1). A picture is O(contracts), once a minute, made
//! in slices with a pause between them so it cannot sit on a core.
//!
//! # What is believed
//!
//! - A last price and a day volume count only when the trade happened on the
//!   day the packet arrived, and not in the future. A contract that has not
//!   traded today still gives its live bid, ask and open interest.
//! - A late copy (an older trade, or a lower volume at the same trade time)
//!   changes nothing.
//! - A side of the book that is gone is gone: its old price is not kept.
//! - The spot kept with a reading is the spot when that packet was read, so a
//!   quiet option's old price is never paired with a new spot.
//!
//! # A restart in the middle of the day
//!
//! Everything starts empty, and each contract is known again from its next
//! packet. Until then it reads "no update yet today".

use std::collections::HashMap;

use tickvault_common::constants::{
    EXCHANGE_SEGMENT_BSE_FNO, EXCHANGE_SEGMENT_MCX_COMM, EXCHANGE_SEGMENT_NSE_FNO,
    MAX_DAILY_UNIVERSE_SIZE,
};
use tickvault_common::contract_clock::{
    CloseRefusal, DerivativeKind, SessionKind, contract_close, ist_midnight_secs,
};
use tickvault_common::expiry_days::date_of_ymd;
use tickvault_common::moneyness::{Moneyness, OptionLeg, atm_strike_paise, price_to_paise_guarded};
use tickvault_common::option_chain::pcr::{Pcr, pcr_of};
use tickvault_common::option_chain::{
    ChainGroup, ChainRow, ChainSnapshot, Known, OpenInterest, Unknown,
};
use tickvault_common::price_precision::f32_to_f64_clean;
use tickvault_common::session_window::mcx_close_secs_of_day_ist;
use tickvault_trading::brutex_host::contract_sheet::ContractLookup;
use tickvault_trading::brutex_host::strike_rule::RuleRefusal;

use super::ContractKey;
use super::flow::FlowState;
use super::greeks::{GreeksInput, greeks_of};
use super::history::DayHistory;
use super::layout::{Layout, LayoutGroup, LayoutRow, McxContractsDay, is_admitted_option_fact};
use super::tap::{ChainPacket, PacketKind};
use super::yesterday::YesterdayOpenInterest;
use crate::contract_facts::ContractFactsDay;
use crate::expiry_scope_check::ymd_of;

const NANOS_PER_SEC: i64 = 1_000_000_000;
const SECS_PER_DAY: i64 = 86_400;
/// A trade stamped further ahead of its arrival than this is not believed.
const FUTURE_TRADE_SKEW_SECS: i64 = 5;
/// Rows between two pauses while a picture is made.
pub const ROWS_PER_SLICE: usize = 512;

/// What is known about one contract right now. Everything is of the current
/// IST day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Reading {
    /// When the newest packet arrived, IST epoch nanoseconds.
    pub updated_ist_ns: Option<i64>,
    pub last_paise: Option<i64>,
    pub last_trade_ist_secs: Option<i64>,
    pub day_volume: Option<u32>,
    pub bid_paise: Option<i64>,
    pub ask_paise: Option<i64>,
    pub bid_qty: u32,
    pub ask_qty: u32,
    /// When that bid and ask arrived, IST epoch nanoseconds.
    pub book_ist_ns: Option<i64>,
    pub open_interest: OpenInterest,
    /// The share's or index's price when the newest packet was read.
    pub spot_paise: Option<i64>,
    /// [`ChainPacket::loss_seq`] of the newest packet, or another number when
    /// a packet may have been lost right after it.
    pub loss_seq: u32,
}

fn paise(rupees: f32) -> Option<i64> {
    price_to_paise_guarded(f32_to_f64_clean(rupees))
}

impl Reading {
    /// Whether `p` says something older than what is held. O(1).
    fn is_late(&self, p: &ChainPacket) -> bool {
        let Some(held_at) = self.last_trade_ist_secs else {
            return false;
        };
        let at = i64::from(p.trade_ist_secs);
        at < held_at
            || (at == held_at
                && p.kind != PacketKind::Ticker
                && self.day_volume.is_some_and(|held| p.day_volume < held))
    }

    /// Takes a packet that is not late. O(1).
    fn take(&mut self, p: &ChainPacket, spot_paise: Option<i64>) {
        self.updated_ist_ns = self.updated_ist_ns.max(Some(p.received_ist_ns));
        self.spot_paise = spot_paise;
        self.loss_seq = p.loss_seq;
        let at = i64::from(p.trade_ist_secs);
        let arrived = p.received_ist_ns.div_euclid(NANOS_PER_SEC);
        let traded_today = at.div_euclid(SECS_PER_DAY) == arrived.div_euclid(SECS_PER_DAY)
            && at <= arrived.saturating_add(FUTURE_TRADE_SKEW_SECS);
        if traded_today && let Some(last) = paise(p.last) {
            self.last_paise = Some(last);
            self.last_trade_ist_secs = Some(at);
            if p.kind != PacketKind::Ticker {
                self.day_volume = Some(p.day_volume);
            }
        }
        if p.kind == PacketKind::Full {
            self.bid_paise = paise(p.bid);
            self.ask_paise = paise(p.ask);
            self.bid_qty = p.bid_qty;
            self.ask_qty = p.ask_qty;
            self.book_ist_ns = Some(p.received_ist_ns);
            self.open_interest = OpenInterest::from_wire(p.open_interest);
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Held {
    reading: Reading,
    flow: FlowState,
}

/// A share's or index's price and when it last traded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spot {
    pub paise: i64,
    pub trade_ist_secs: i64,
}

/// The moment a picture is made for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moment {
    pub now_ist_ns: i64,
    /// Start of the minute just closed, IST epoch seconds.
    pub minute_ist_secs: i64,
    pub session: SessionKind,
    pub packets_missed: u64,
}

/// See the module docs.
#[derive(Debug)]
pub struct ChainKeeper {
    /// IST day number of everything held.
    day: i64,
    held: HashMap<ContractKey, Held, ahash::RandomState>,
    since_ist_ns: Option<i64>,
    layout: Option<Layout>,
    history: DayHistory,
    yearly_rate: f64,
    old_after_secs: u32,
    /// The newest loss count seen, and the latest moment that loss can have
    /// happened (IST epoch nanoseconds).
    loss_seq: u32,
    lost_by_ist_ns: i64,
}

impl ChainKeeper {
    #[must_use]
    pub fn new(yearly_rate: f64, old_after_secs: u32) -> Self {
        Self {
            day: i64::MIN,
            held: HashMap::default(),
            since_ist_ns: None,
            layout: None,
            history: DayHistory::default(),
            yearly_rate,
            old_after_secs,
            loss_seq: 0,
            lost_by_ist_ns: i64::MIN,
        }
    }

    /// Called before each packet with its loss count. The count moves when a
    /// frame is shed, while older ones still wait in the socket ring, so the
    /// gap can be anywhere up to `by_ist_ns`. O(1).
    pub fn note_loss(&mut self, loss_seq: u32, by_ist_ns: i64) {
        if loss_seq != self.loss_seq {
            self.loss_seq = loss_seq;
            self.lost_by_ist_ns = by_ist_ns;
        }
    }

    /// Forgets everything when `day` is a new IST day. O(1) otherwise.
    pub fn roll_to(&mut self, day: i64) {
        if day != self.day {
            self.day = day;
            self.held.clear();
            self.since_ist_ns = None;
            self.layout = None;
            self.history = DayHistory::default();
        }
    }

    /// The shape the next picture takes.
    pub fn set_layout(&mut self, layout: Layout) {
        self.layout = Some(layout);
    }

    /// Whether the installed layout already equals `other`. O(layout).
    #[must_use]
    pub fn layout_eq(&self, other: &Layout) -> bool {
        self.layout.as_ref() == Some(other)
    }

    /// Drops any early-boot reading whose contract is now known to be a
    /// non-option (such as an NSE or BSE future), reclaiming slots under
    /// [`MAX_DAILY_UNIVERSE_SIZE`] and repairing `since_ist_ns` so an
    /// early-boot future's timestamp never pollutes it. Unknown or ambiguous
    /// keys stay untouched. O(held), called when today's contract facts are
    /// installed.
    pub fn prune_known_non_options(&mut self, facts: &ContractFactsDay) {
        let before = self.held.len();
        self.held.retain(|k, _| {
            !matches!(
                facts.lookup(k.0, k.1),
                ContractLookup::Known(f) if !is_admitted_option_fact(f)
            )
        });
        if self.held.is_empty() {
            self.since_ist_ns = None;
        } else if self.held.len() < before {
            self.since_ist_ns = self
                .held
                .values()
                .filter_map(|h| h.reading.updated_ist_ns)
                .min();
        }
    }

    /// Drops any early-boot reading whose key is a known MCX `FUTCOM` future,
    /// reclaiming slots under [`MAX_DAILY_UNIVERSE_SIZE`] and recomputing
    /// `since_ist_ns` identically to [`Self::prune_known_non_options`]. O(held).
    pub(super) fn prune_known_mcx_futures(&mut self, mcx: &McxContractsDay) {
        let before = self.held.len();
        self.held
            .retain(|k, _| !(k.1 == EXCHANGE_SEGMENT_MCX_COMM && mcx.is_known_future(k.0)));
        if self.held.is_empty() {
            self.since_ist_ns = None;
        } else if self.held.len() < before {
            self.since_ist_ns = self
                .held
                .values()
                .filter_map(|h| h.reading.updated_ist_ns)
                .min();
        }
    }

    /// What is held for one contract.
    #[must_use]
    pub fn reading(&self, key: ContractKey) -> Option<Reading> {
        self.held.get(&key).map(|h| h.reading)
    }

    /// One packet, with the spot of now. A packet of another day is not taken.
    /// Past the subscription ceiling a new contract is not taken either (no
    /// more can be on our sockets). Single `ahash` probe on updates, O(1).
    pub fn on_packet(&mut self, p: &ChainPacket, spot_paise: Option<i64>) {
        if p.received_ist_ns.div_euclid(SECS_PER_DAY * NANOS_PER_SEC) != self.day {
            return;
        }
        let key = (p.security_id, p.segment);
        if let Some(held) = self.held.get_mut(&key) {
            self.since_ist_ns.get_or_insert(p.received_ist_ns);
            if held.reading.is_late(p) {
                return;
            }
            held.flow.note(&held.reading, p);
            held.reading.take(p, spot_paise);
            if p.received_ist_ns <= self.lost_by_ist_ns {
                // A lost packet can lie between this one and the next.
                held.reading.loss_seq = p.loss_seq.wrapping_sub(1);
            }
            return;
        }
        if self.held.len() >= MAX_DAILY_UNIVERSE_SIZE {
            return;
        }
        self.since_ist_ns.get_or_insert(p.received_ist_ns);
        let mut held = Held::default();
        if held.reading.is_late(p) {
            return;
        }
        held.flow.note(&held.reading, p);
        held.reading.take(p, spot_paise);
        if p.received_ist_ns <= self.lost_by_ist_ns {
            // A lost packet can lie between this one and the next.
            held.reading.loss_seq = p.loss_seq.wrapping_sub(1);
        }
        self.held.insert(key, held);
    }

    /// The picture at `at`, or `None` while there is no contract to show.
    /// `pause` runs after every [`ROWS_PER_SLICE`] rows. O(contracts), plus
    /// whatever [`greeks_of`] costs a row.
    pub fn picture(
        &mut self,
        at: &Moment,
        spot_of: impl Fn(ContractKey) -> Option<Spot>,
        yesterday: Option<&YesterdayOpenInterest>,
        mut pause: impl FnMut(),
    ) -> Option<ChainSnapshot> {
        let layout = self.layout.as_ref().filter(|l| !l.groups.is_empty())?;
        let mut out = ChainSnapshot {
            minute_ist_secs: at.minute_ist_secs,
            built_ist_ns: at.now_ist_ns,
            since_ist_ns: self.since_ist_ns,
            packets_missed: at.packets_missed,
            unplaced: layout.unplaced,
            old_after_secs: self.old_after_secs,
            groups: Vec::with_capacity(layout.groups.len()),
            rows: Vec::with_capacity(layout.rows.len()),
        };
        let minute = at.minute_ist_secs;
        for g in &layout.groups {
            let spot = g.underlying_key.and_then(&spot_of);
            let money = at_the_money(g, spot);
            let ends = ends_ist_secs(g, ymd_of(layout.day), at.session);
            let input = GreeksInput {
                now_ist_ns: at.now_ist_ns,
                ends_ist_secs: ends.and_then(|end| {
                    if end > at.minute_ist_secs {
                        Ok(end)
                    } else {
                        Err(Unknown::Expired)
                    }
                }),
                yearly_rate: self.yearly_rate,
                spot_traded_ist_secs: spot.map(|s| s.trade_ist_secs),
            };
            let from = out.rows.len();
            for r in layout.rows.get(g.rows.clone()).unwrap_or(&[]) {
                let held = self.held.get_mut(&r.key);
                out.rows
                    .push(row_of(g, r, held, money.ok(), yesterday, &input, minute));
                if out.rows.len().is_multiple_of(ROWS_PER_SLICE) {
                    pause();
                }
            }
            let rows = from..out.rows.len();
            let mut group = ChainGroup {
                underlying: g.underlying.clone(),
                underlying_key: g.underlying_key,
                option_segment: g.option_segment,
                kind: g.kind,
                expiry_ymd: g.expiry_ymd,
                ends_ist_secs: ends,
                spot_paise: spot.map(|s| s.paise),
                spot_trade_ist_secs: spot.map(|s| s.trade_ist_secs),
                at_the_money_paise: money.map(|m| m.strike_paise),
                strikes_listed: g.strikes,
                contracts_listed: u32::try_from(rows.len()).unwrap_or(u32::MAX),
                contracts_watched: g.watched,
                pcr: Pcr::default(),
                history: std::sync::Arc::from([]),
                rows,
            };
            group.pcr = pcr_of(out.rows_of(&group));
            group.history = self.history.note_minute(at.minute_ist_secs, &group);
            out.groups.push(group);
        }
        Some(out)
    }
}

/// Where the money is on a group's list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Money {
    rung: i64,
    strike_paise: i64,
    /// The at-the-money strike and the gap of the fixed grid, where the
    /// underlying has one.
    grid: Option<(i64, i64)>,
}

/// The listed strike nearest the spot, a tie taking the higher one (brutex
/// `costs::strike::at_the_money`). O(log strikes) plus one walk to it.
fn at_the_money(g: &LayoutGroup, spot: Option<Spot>) -> Known<Money> {
    let spot = spot.ok_or(Unknown::NoSpot)?.paise;
    let ladder = g.ladder.as_ref().ok_or(Unknown::SpotOffTheList)?;
    let at = ladder.at_the_money_index(spot).map_err(|e| match e {
        RuleRefusal::NoSpot => Unknown::NoSpot,
        _ => Unknown::SpotOffTheList,
    })?;
    Ok(Money {
        rung: i64::try_from(at).map_err(|_| Unknown::SpotOffTheList)?,
        strike_paise: ladder.strikes().nth(at).ok_or(Unknown::SpotOffTheList)?,
        grid: ladder
            .grid_step_paise()
            .and_then(|step| Some((atm_strike_paise(spot, step)?, step))),
    })
}

/// When the group's contracts stop trading for good, IST epoch seconds. A
/// special session matters only when it is the expiry day itself. O(1).
fn ends_ist_secs(g: &LayoutGroup, today_ymd: u32, session: SessionKind) -> Known<i64> {
    ends_of(g.kind, g.option_segment, g.expiry_ymd, today_ymd, session)
}

fn ends_of(
    kind: DerivativeKind,
    option_segment: u8,
    expiry_ymd: u32,
    today_ymd: u32,
    session: SessionKind,
) -> Known<i64> {
    if today_ymd > expiry_ymd {
        return Err(Unknown::Expired);
    }
    let session = if today_ymd == expiry_ymd {
        session
    } else {
        SessionKind::Regular
    };
    let why = |_: CloseRefusal| Unknown::NoClosingTime;
    match option_segment {
        EXCHANGE_SEGMENT_NSE_FNO | EXCHANGE_SEGMENT_BSE_FNO => {
            let close = contract_close(kind, expiry_ymd, expiry_ymd, session).map_err(why)?;
            let midnight = ist_midnight_secs(expiry_ymd).map_err(why)?;
            Ok(midnight.saturating_add(i64::from(close)))
        }
        EXCHANGE_SEGMENT_MCX_COMM => {
            if session != SessionKind::Regular {
                return Err(Unknown::NoClosingTime);
            }
            let expiry_date = date_of_ymd(expiry_ymd).ok_or(Unknown::NoClosingTime)?;
            let close = mcx_close_secs_of_day_ist(expiry_date);
            let midnight = ist_midnight_secs(expiry_ymd).map_err(why)?;
            Ok(midnight.saturating_add(i64::from(close)))
        }
        // No source for another exchange's closing time is recorded.
        _ => Err(Unknown::NoClosingTime),
    }
}

/// Listed strikes between a contract's strike and the money. O(1).
struct Place {
    class: Moneyness,
    from_money: Option<i32>,
    above_money: Option<i32>,
    differs_from_grid: bool,
}

/// brutex's count and sign (`costs::moneyness`): strikes above the money are
/// out of it for a call and in it for a put; out of the money is positive.
fn place(r: &LayoutRow, money: Option<Money>) -> Place {
    let nowhere = Place {
        class: Moneyness::Unknown,
        from_money: None,
        above_money: None,
        differs_from_grid: false,
    };
    let (Some(rung), Some(money)) = (r.rung, money) else {
        return nowhere;
    };
    let above = i64::from(rung) - money.rung;
    let Ok(above_money) = i32::try_from(above) else {
        return nowhere;
    };
    let from_money = match r.leg {
        OptionLeg::Ce => above_money,
        OptionLeg::Pe => above_money.saturating_neg(),
    };
    Place {
        class: match from_money {
            0 => Moneyness::Atm,
            n if n < 0 => Moneyness::Itm,
            _ => Moneyness::Otm,
        },
        from_money: Some(from_money),
        above_money: Some(above_money),
        differs_from_grid: money.grid.is_some_and(|(atm, step)| {
            r.strike_paise.saturating_sub(atm) != above.saturating_mul(step)
        }),
    }
}

/// Open interest now less the previous session's last. O(1).
fn change_of(
    r: &LayoutRow,
    now: OpenInterest,
    yesterday: Option<&YesterdayOpenInterest>,
) -> Known<i64> {
    let now = now.held().ok_or(Unknown::NoOpenInterest)?;
    let before = yesterday
        .and_then(|y| y.shares.get(&r.key))
        .ok_or(Unknown::NoYesterday)?;
    Ok(i64::from(now) - i64::from(*before))
}

fn row_of(
    g: &LayoutGroup,
    r: &LayoutRow,
    held: Option<&mut Held>,
    money: Option<Money>,
    yesterday: Option<&YesterdayOpenInterest>,
    input: &GreeksInput,
    minute_ist_secs: i64,
) -> ChainRow {
    let nothing = if r.watched {
        Unknown::NoPacketYet
    } else {
        Unknown::NotWatched
    };
    let heard = held.is_some();
    let lot = r.lot.filter(|_| !r.lot_in_doubt);
    let (reading, flow) = held.map_or((Reading::default(), Err(nothing)), |h| {
        let flow = h.flow.close_minute(minute_ist_secs);
        (h.reading, flow.map(|m| m.in_whole_lots(lot)))
    });
    let place = place(r, money);
    let mut row = ChainRow {
        security_id: r.key.0,
        segment: r.key.1,
        contract: r.contract.clone(),
        leg: r.leg,
        strike_paise: r.strike_paise,
        expiry_ymd: g.expiry_ymd,
        lot: r.lot,
        lot_in_doubt: r.lot_in_doubt,
        watched: r.watched,
        last_paise: reading.last_paise,
        last_trade_ist_secs: reading.last_trade_ist_secs,
        bid_paise: reading.bid_paise,
        ask_paise: reading.ask_paise,
        open_interest: reading.open_interest,
        open_interest_change: if heard {
            change_of(r, reading.open_interest, yesterday)
        } else {
            Err(nothing)
        },
        day_volume: reading.day_volume,
        updated_ist_ns: reading.updated_ist_ns,
        spot_then_paise: reading.spot_paise,
        class: place.class,
        steps_from_money: place.from_money,
        steps_above_money: place.above_money,
        differs_from_grid: place.differs_from_grid,
        greeks: Err(nothing),
        flow,
    };
    if heard {
        row.greeks = greeks_of(&row, input);
    }
    row
}

#[cfg(test)]
#[path = "keeper_tests.rs"]
mod tests;

#[cfg(test)]
mod wave42_tests {
    use super::super::fixture::{NIFTY_IDS, NS, chain, facts, packet, watched};
    use super::super::layout::build_layout;
    use super::*;

    #[test]
    fn test_wave42_final_minute_expiry_greeks_not_wiped() {
        let exp_ymd = 20_261_229u32;
        let exp_midnight = ist_midnight_secs(exp_ymd).expect("date");
        let exp_day = exp_midnight / SECS_PER_DAY;
        for (class, underlying, spot_p, strike_p, close_sod, opt_ltp) in [
            ("OPTIDX", "NIFTY", 2_400_000, 2_400_000, 55_800i64, 15.0f32), // 15:30 index close
            ("OPTSTK", "RELIANCE", 130_000, 130_000, 56_700i64, 1.0f32),   // 15:45 stock close
        ] {
            let table = facts(&chain(class, underlying, exp_ymd, &[strike_p], NIFTY_IDS));
            let mut keeper = ChainKeeper::new(0.06, 5);
            keeper.roll_to(exp_day);
            keeper.set_layout(build_layout(&table, &watched(&[NIFTY_IDS]), |_| {
                Some((13, 0))
            }));

            // Trade at 15:29:30 (index) or 15:44:30 (stock) — 30 seconds before expiry.
            let final_minute_start = exp_midnight + close_sod - 60;
            let trade_at = final_minute_start + 30;
            let mut pkt = packet(NIFTY_IDS, trade_at, opt_ltp, 650);
            pkt.received_ist_ns = trade_at * NS;
            keeper.on_packet(&pkt, Some(spot_p));

            // Snapshot for final minute is taken at `final_minute_start + 62` (= close + 2s).
            let final_moment = Moment {
                now_ist_ns: (final_minute_start + 62) * NS,
                minute_ist_secs: final_minute_start,
                session: SessionKind::Regular,
                packets_missed: 0,
            };
            let snap = keeper
                .picture(
                    &final_moment,
                    |_| {
                        Some(Spot {
                            paise: spot_p,
                            trade_ist_secs: exp_midnight + 55_790,
                        })
                    },
                    None,
                    || {},
                )
                .expect("snapshot");
            assert_ne!(
                snap.rows[0].greeks,
                Err(Unknown::Expired),
                "{class} final-minute Greeks must not be wiped to Expired at close+2s"
            );
            assert!(
                snap.rows[0].greeks.is_ok(),
                "{class} final-minute Greeks expected Ok, got {:?}",
                snap.rows[0].greeks
            );

            // Minute starting AT close (`15:30` / `15:45`) IS expired.
            let after_moment = Moment {
                now_ist_ns: (exp_midnight + close_sod + 62) * NS,
                minute_ist_secs: exp_midnight + close_sod,
                session: SessionKind::Regular,
                packets_missed: 0,
            };
            let after_snap = keeper
                .picture(
                    &after_moment,
                    |_| {
                        Some(Spot {
                            paise: spot_p,
                            trade_ist_secs: exp_midnight + 55_790,
                        })
                    },
                    None,
                    || {},
                )
                .expect("after snapshot");
            assert_eq!(after_snap.rows[0].greeks, Err(Unknown::Expired));
        }
    }
}

#[cfg(test)]
mod wave46_tests {
    use tickvault_common::constants::EXCHANGE_SEGMENT_BSE_FNO;

    use super::super::fixture::{NIFTY_IDS, chain, facts, packet, ten};
    use super::*;
    use crate::dhan_contract_universe::ContractRow;

    fn future_row(id: u64, exchange: &str, class: &str, underlying: &str, lot: u32) -> ContractRow {
        ContractRow {
            i: id,
            x: exchange.into(),
            c: class.into(),
            e: 20_261_229,
            s: 0,
            l: String::new(),
            u: underlying.into(),
            z: lot,
        }
    }

    #[test]
    fn test_wave46_prune_known_non_options_evicts_futures_and_keeps_options() {
        let mut rows = chain("OPTIDX", "NIFTY", 20_261_229, &[2_400_000], NIFTY_IDS);
        rows.push(future_row(50_001, "NSE", "FUTIDX", "NIFTY", 75));
        rows.push(future_row(50_002, "NSE", "FUTSTK", "RELIANCE", 500));
        rows.push(future_row(60_001, "BSE", "FUTIDX", "SENSEX", 20));
        let table = facts(&rows);

        let day = ten().div_euclid(SECS_PER_DAY);
        let mut keeper = ChainKeeper::new(0.06, 5);
        keeper.roll_to(day);

        // Early-boot packets arrive before `facts` is loaded: option, NSE
        // index/stock futures, BSE SENSEX future, and an unlisted derivative.
        let opt_pkt = packet(NIFTY_IDS, ten(), 100.0, 650);
        let nse_idx_fut = packet(50_001, ten(), 24_050.0, 150);
        let nse_stk_fut = packet(50_002, ten(), 1_305.0, 500);
        let mut bse_idx_fut = packet(60_001, ten(), 79_500.0, 40);
        bse_idx_fut.segment = EXCHANGE_SEGMENT_BSE_FNO;
        let unknown_pkt = packet(99_999, ten(), 50.0, 100);

        for pkt in [
            &opt_pkt,
            &nse_idx_fut,
            &nse_stk_fut,
            &bse_idx_fut,
            &unknown_pkt,
        ] {
            keeper.on_packet(pkt, Some(2_400_000));
        }
        assert_eq!(keeper.held.len(), 5);

        keeper.prune_known_non_options(&table);

        assert_eq!(keeper.held.len(), 2);
        assert!(
            keeper
                .reading((NIFTY_IDS, EXCHANGE_SEGMENT_NSE_FNO))
                .is_some()
        );
        assert!(keeper.reading((99_999, EXCHANGE_SEGMENT_NSE_FNO)).is_some());
        assert!(keeper.reading((50_001, EXCHANGE_SEGMENT_NSE_FNO)).is_none());
        assert!(keeper.reading((50_002, EXCHANGE_SEGMENT_NSE_FNO)).is_none());
        assert!(keeper.reading((60_001, EXCHANGE_SEGMENT_BSE_FNO)).is_none());
    }

    #[test]
    fn test_wave46_prune_known_non_options_resets_and_recomputes_since_ist_ns() {
        use super::super::fixture::NS;

        let mut rows = chain(
            "OPTIDX",
            "NIFTY",
            20_261_229,
            &[2_400_000, 2_405_000],
            NIFTY_IDS,
        );
        rows.push(future_row(50_001, "NSE", "FUTIDX", "NIFTY", 75));
        rows.push(future_row(60_001, "BSE", "FUTIDX", "SENSEX", 20));
        let table = facts(&rows);
        let day = ten().div_euclid(SECS_PER_DAY);

        // Case 1: Only futures ticked early-boot -> pruning empties `held` and resets
        // `since_ist_ns` back to `None` so future timestamps never pollute it.
        let mut only_futures = ChainKeeper::new(0.06, 5);
        only_futures.roll_to(day);
        let nse_fut = packet(50_001, ten() - 30, 24_050.0, 150);
        let mut bse_fut = packet(60_001, ten() - 25, 79_500.0, 40);
        bse_fut.segment = EXCHANGE_SEGMENT_BSE_FNO;
        only_futures.on_packet(&nse_fut, Some(2_400_000));
        only_futures.on_packet(&bse_fut, Some(79_400_000));
        assert_eq!(only_futures.since_ist_ns, Some((ten() - 30) * NS));
        only_futures.prune_known_non_options(&table);
        assert!(only_futures.held.is_empty());
        assert_eq!(only_futures.since_ist_ns, None);

        // Case 2: Future ticked first at T-30, then options ticked at T-10 and T-5 ->
        // pruning removes the future and recomputes `since_ist_ns` as min over remaining
        // options (T-10, NOT the evicted future's T-30).
        let mut mixed = ChainKeeper::new(0.06, 5);
        mixed.roll_to(day);
        let opt_early = packet(NIFTY_IDS, ten() - 10, 100.0, 650);
        let opt_late = packet(NIFTY_IDS + 1, ten() - 5, 95.0, 650);
        mixed.on_packet(&nse_fut, Some(2_400_000));
        mixed.on_packet(&opt_early, Some(2_400_000));
        mixed.on_packet(&opt_late, Some(2_400_000));
        assert_eq!(mixed.since_ist_ns, Some((ten() - 30) * NS));
        mixed.prune_known_non_options(&table);
        assert_eq!(mixed.held.len(), 2);
        assert_eq!(mixed.since_ist_ns, Some((ten() - 10) * NS));
    }

    #[test]
    fn test_wave46_layout_eq_matches_installed_layout() {
        use super::super::layout::build_layout;

        let mut rows = chain(
            "OPTIDX",
            "NIFTY",
            20_261_229,
            &[2_400_000, 2_405_000],
            NIFTY_IDS,
        );
        rows.push(future_row(50_001, "NSE", "FUTIDX", "NIFTY", 75));
        rows.push(future_row(60_001, "BSE", "FUTIDX", "SENSEX", 20));
        let table = facts(&rows);

        let base = build_layout(&table, &[(NIFTY_IDS, EXCHANGE_SEGMENT_NSE_FNO)], |_| {
            Some((13, 0))
        });
        let with_futures = build_layout(
            &table,
            &[
                (NIFTY_IDS, EXCHANGE_SEGMENT_NSE_FNO),
                (50_001, EXCHANGE_SEGMENT_NSE_FNO),
                (60_001, EXCHANGE_SEGMENT_BSE_FNO),
            ],
            |_| Some((13, 0)),
        );
        let with_more_options = build_layout(
            &table,
            &[
                (NIFTY_IDS, EXCHANGE_SEGMENT_NSE_FNO),
                (NIFTY_IDS + 1, EXCHANGE_SEGMENT_NSE_FNO),
            ],
            |_| Some((13, 0)),
        );

        let mut keeper = ChainKeeper::new(0.06, 5);
        assert!(!keeper.layout_eq(&base));
        keeper.set_layout(base.clone());
        assert!(keeper.layout_eq(&base));
        assert!(keeper.layout_eq(&with_futures));
        assert!(!keeper.layout_eq(&with_more_options));
    }
}

#[cfg(test)]
mod wave47_tests {
    use chrono::NaiveDate;
    use tickvault_common::constants::{
        CSV_EXCHANGE_MCX, CSV_INSTRUMENT_FUTCOM, CSV_INSTRUMENT_OPTFUT, EXCHANGE_SEGMENT_BSE_EQ,
        MCX_CLOSE_SUMMER_SECS_OF_DAY_IST, MCX_CLOSE_WINTER_SECS_OF_DAY_IST,
    };

    use super::super::fixture::{NIFTY_IDS, NS, chain, facts, packet, ten, today};
    use super::super::layout::{McxContractsDay, build_layout_with_mcx};
    use super::*;
    use crate::contract_facts::build_contract_facts;
    use crate::contract_facts::tests::calendar;
    use crate::dhan_contract_universe::ContractRow;

    fn mcx_row(
        id: u64,
        class: &str,
        underlying: &str,
        expiry: u32,
        strike: i64,
        leg: &str,
    ) -> ContractRow {
        ContractRow {
            i: id,
            x: CSV_EXCHANGE_MCX.into(),
            c: class.into(),
            e: expiry,
            s: strike,
            l: leg.into(),
            u: underlying.into(),
            z: 100,
        }
    }

    #[test]
    fn test_wave47_ends_of_mcx_summer_winter_and_bse_refused() {
        // Summer expiry (2026-07-15, US DST): MCX closes at 23:30 IST (84_600).
        let summer = 20_260_715_u32;
        let summer_mid = ist_midnight_secs(summer).expect("summer date");
        assert_eq!(
            ends_of(
                DerivativeKind::Stock,
                EXCHANGE_SEGMENT_MCX_COMM,
                summer,
                summer,
                SessionKind::Regular,
            ),
            Ok(summer_mid + i64::from(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST))
        );

        // Winter expiry (2026-12-29): MCX closes at 23:55 IST (86_100).
        let winter = 20_261_229_u32;
        let winter_mid = ist_midnight_secs(winter).expect("winter date");
        assert_eq!(
            ends_of(
                DerivativeKind::Stock,
                EXCHANGE_SEGMENT_MCX_COMM,
                winter,
                winter,
                SessionKind::Regular,
            ),
            Ok(winter_mid + i64::from(MCX_CLOSE_WINTER_SECS_OF_DAY_IST))
        );

        // Expired -> Expired; special/unknown on expiry day -> NoClosingTime;
        // BSE_FNO matches NSE_FNO closing time; equity/unknown segments -> NoClosingTime.
        assert_eq!(
            ends_of(
                DerivativeKind::Stock,
                EXCHANGE_SEGMENT_MCX_COMM,
                winter,
                20_261_230,
                SessionKind::Regular,
            ),
            Err(Unknown::Expired)
        );
        assert_eq!(
            ends_of(
                DerivativeKind::Stock,
                EXCHANGE_SEGMENT_MCX_COMM,
                winter,
                winter,
                SessionKind::Special,
            ),
            Err(Unknown::NoClosingTime)
        );
        let nse_index_close = ends_of(
            DerivativeKind::Index,
            EXCHANGE_SEGMENT_NSE_FNO,
            winter,
            winter,
            SessionKind::Regular,
        );
        assert_eq!(
            ends_of(
                DerivativeKind::Index,
                EXCHANGE_SEGMENT_BSE_FNO,
                winter,
                winter,
                SessionKind::Regular,
            ),
            nse_index_close
        );
        assert_eq!(
            ends_of(
                DerivativeKind::Index,
                EXCHANGE_SEGMENT_BSE_FNO,
                winter,
                winter,
                SessionKind::Regular,
            ),
            Ok(winter_mid + 55_800)
        );
        assert_eq!(
            ends_of(
                DerivativeKind::Index,
                EXCHANGE_SEGMENT_BSE_FNO,
                winter,
                winter,
                SessionKind::Special,
            ),
            Err(Unknown::NoClosingTime)
        );
        for non_option_seg in [EXCHANGE_SEGMENT_BSE_EQ, 99] {
            assert_eq!(
                ends_of(
                    DerivativeKind::Index,
                    non_option_seg,
                    winter,
                    winter,
                    SessionKind::Regular,
                ),
                Err(Unknown::NoClosingTime),
                "segment {non_option_seg}"
            );
        }
    }

    #[test]
    fn test_wave47_mcx_final_minute_black76_summer_and_winter_stay_alive_then_expire() {
        for (date_ymd, date, close_sod) in [
            (
                20_260_715_u32,
                NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer"),
                i64::from(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST),
            ),
            (
                20_261_229_u32,
                NaiveDate::from_ymd_opt(2026, 12, 29).expect("winter"),
                i64::from(MCX_CLOSE_WINTER_SECS_OF_DAY_IST),
            ),
        ] {
            let mid = ist_midnight_secs(date_ymd).expect("midnight");
            let day = mid / SECS_PER_DAY;
            let empty_nse = build_contract_facts(&[], date, &calendar(), &[]);
            let mcx_rows = vec![
                mcx_row(90_001, CSV_INSTRUMENT_FUTCOM, "CRUDEOIL", date_ymd, 0, ""),
                mcx_row(
                    91_001,
                    CSV_INSTRUMENT_OPTFUT,
                    "CRUDEOIL",
                    date_ymd,
                    600_000,
                    "CE",
                ),
                mcx_row(
                    91_002,
                    CSV_INSTRUMENT_OPTFUT,
                    "CRUDEOIL",
                    date_ymd,
                    600_000,
                    "PE",
                ),
                mcx_row(
                    91_003,
                    CSV_INSTRUMENT_OPTFUT,
                    "CRUDEOIL",
                    date_ymd,
                    605_000,
                    "CE",
                ),
                mcx_row(
                    91_004,
                    CSV_INSTRUMENT_OPTFUT,
                    "CRUDEOIL",
                    date_ymd,
                    605_000,
                    "PE",
                ),
            ];
            let mcx = McxContractsDay::from_rows(&mcx_rows, date);
            let layout = build_layout_with_mcx(
                &empty_nse,
                Some(&mcx),
                &[(91_001, EXCHANGE_SEGMENT_MCX_COMM)],
                |_| None,
            );
            let mut keeper = ChainKeeper::new(0.07, 5);
            keeper.roll_to(day);
            keeper.set_layout(layout);

            // Final minute: 23:29:30 (summer) or 23:54:30 (winter), 30s before close.
            let final_min = mid + close_sod - 60;
            let trade_at = final_min + 30;
            let mut pkt = packet(91_001, trade_at, 8.0, 200);
            pkt.segment = EXCHANGE_SEGMENT_MCX_COMM;
            pkt.received_ist_ns = trade_at * NS;
            keeper.on_packet(&pkt, Some(600_000));

            let moment = Moment {
                now_ist_ns: (final_min + 62) * NS,
                minute_ist_secs: final_min,
                session: SessionKind::Regular,
                packets_missed: 0,
            };
            let snap = keeper
                .picture(
                    &moment,
                    |k| {
                        (k == (90_001, EXCHANGE_SEGMENT_MCX_COMM)).then_some(Spot {
                            paise: 600_000,
                            trade_ist_secs: trade_at - 1,
                        })
                    },
                    None,
                    || {},
                )
                .expect("MCX final-minute snapshot");
            assert_eq!(snap.groups.len(), 1);
            assert_eq!(snap.groups[0].ends_ist_secs, Ok(mid + close_sod));
            assert!(
                snap.rows[0].greeks.is_ok(),
                "MCX final minute on {date_ymd} must produce Black-76 Greeks, got {:?}",
                snap.rows[0].greeks
            );
            let g = snap.rows[0].greeks.expect("valid Black-76 Greeks");
            assert!(g.rho_per_rate_point < 0.0, "Black-76 rho is negative");

            // At close (`23:30` summer / `23:55` winter), contract is Expired.
            let after_moment = Moment {
                now_ist_ns: (mid + close_sod + 62) * NS,
                minute_ist_secs: mid + close_sod,
                session: SessionKind::Regular,
                packets_missed: 0,
            };
            let after = keeper
                .picture(
                    &after_moment,
                    |_| {
                        Some(Spot {
                            paise: 600_000,
                            trade_ist_secs: trade_at - 1,
                        })
                    },
                    None,
                    || {},
                )
                .expect("after-close snapshot");
            assert_eq!(after.rows[0].greeks, Err(Unknown::Expired));
        }
    }

    #[test]
    fn test_wave47_prune_known_mcx_futures_evicts_futcom_and_keeps_optfut_and_nse() {
        let day = ten().div_euclid(SECS_PER_DAY);
        let mcx_rows = vec![
            mcx_row(90_001, CSV_INSTRUMENT_FUTCOM, "CRUDEOIL", 20_261_229, 0, ""),
            mcx_row(
                91_001,
                CSV_INSTRUMENT_OPTFUT,
                "CRUDEOIL",
                20_261_229,
                600_000,
                "CE",
            ),
        ];
        let mcx = McxContractsDay::from_rows(&mcx_rows, today());
        let mut keeper = ChainKeeper::new(0.07, 5);
        keeper.roll_to(day);

        let mut fut_pkt = packet(90_001, ten() - 30, 6_000.0, 500);
        fut_pkt.segment = EXCHANGE_SEGMENT_MCX_COMM;
        let mut opt_pkt = packet(91_001, ten() - 10, 120.0, 200);
        opt_pkt.segment = EXCHANGE_SEGMENT_MCX_COMM;
        // Same security_id as MCX future, but on NSE_FNO -> must NOT be pruned by MCX prune!
        let nse_same_id = packet(90_001, ten() - 5, 100.0, 650);

        keeper.on_packet(&fut_pkt, Some(600_000));
        keeper.on_packet(&opt_pkt, Some(600_000));
        keeper.on_packet(&nse_same_id, Some(2_400_000));
        assert_eq!(keeper.since_ist_ns, Some((ten() - 30) * NS));

        keeper.prune_known_mcx_futures(&mcx);
        assert!(
            keeper
                .reading((90_001, EXCHANGE_SEGMENT_MCX_COMM))
                .is_none()
        );
        assert!(
            keeper
                .reading((91_001, EXCHANGE_SEGMENT_MCX_COMM))
                .is_some()
        );
        assert!(keeper.reading((90_001, EXCHANGE_SEGMENT_NSE_FNO)).is_some());
        assert_eq!(keeper.since_ist_ns, Some((ten() - 10) * NS));
        // Keep `facts`/`NIFTY_IDS`/`chain` used via a sanity check.
        let _ = facts(&chain(
            "OPTIDX",
            "NIFTY",
            20_261_229,
            &[2_400_000],
            NIFTY_IDS,
        ));
    }
}
