//! The live option chain as one read-only picture, replaced once a minute.
//!
//! The app builds it (`crates/app/src/option_chain`) from every option packet
//! on the live sockets; the pages, and later the saved tables, read it. It
//! lives here because the API crate cannot depend on the app crate.
//!
//! # What it is not
//!
//! Nothing here is read by a paper order, the risk checks or a strategy
//! (`crates/app/tests/option_chain_isolation_guard.rs`).
//!
//! # Not knowing
//!
//! A number that is not known is `None`, or [`Known`]'s `Err` with the reason.
//! It is never 0 and never a guess. Money is integer paise.
//!
//! # Which contracts
//!
//! Every strike today's contract file lists for each underlying and expiry we
//! listen to. A listed contract that is not on a socket is in the picture with
//! `watched == false` and no numbers.
//!
//! # Cost
//!
//! [`latest_option_chain`] is one lock-free load. Finding a group is a scan of
//! at most a few hundred groups.

pub mod flow;
pub mod greeks;
pub mod pcr;

use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};

use arc_swap::ArcSwapOption;

use crate::contract_clock::DerivativeKind;
use crate::moneyness::{Moneyness, OptionLeg};
use flow::FlowMinute;
use flow::day::FlowDay;
use greeks::Greeks;
use pcr::{DayPoint, Pcr};

/// Why a number is not known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Unknown {
    /// The contract is listed and we do not listen to it.
    NotWatched,
    /// Nothing has arrived for it since this process started today.
    NoPacketYet,
    /// It has not traded today.
    NoTradeToday,
    /// No open interest was reported.
    NoOpenInterest,
    /// The share or index has no price yet today.
    NoSpot,
    /// The spot is outside the listed strikes, or there is only one strike.
    SpotOffTheList,
    /// The contract has ended.
    Expired,
    /// The hour it stops trading is not known (a special session, another
    /// exchange, no calendar).
    NoClosingTime,
    /// Neither a recent trade nor a two-sided quote to work from.
    NoUsablePrice,
    /// No recent trade, and halfway between the buyer and the seller says
    /// nothing: they are too far apart, or past each other.
    SidesTooFarApart,
    /// The share's or index's price had not moved for too long while its
    /// market was open, so it is not the price of that moment.
    SpotStopped,
    /// The price cannot belong to this strike, spot and time.
    PriceImpossible,
    /// Yesterday's number is not there to compare with.
    NoYesterday,
    /// This number is not worked out yet by this version.
    NotWorkedOut,
}

impl Unknown {
    /// Every reason.
    pub const ALL: [Self; 14] = [
        Self::NotWatched,
        Self::NoPacketYet,
        Self::NoTradeToday,
        Self::NoOpenInterest,
        Self::NoSpot,
        Self::SpotOffTheList,
        Self::Expired,
        Self::NoClosingTime,
        Self::NoUsablePrice,
        Self::SidesTooFarApart,
        Self::SpotStopped,
        Self::PriceImpossible,
        Self::NoYesterday,
        Self::NotWorkedOut,
    ];

    /// The fixed label for a stored row.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotWatched => "not_watched",
            Self::NoPacketYet => "no_packet_yet",
            Self::NoTradeToday => "no_trade_today",
            Self::NoOpenInterest => "no_open_interest",
            Self::NoSpot => "no_spot",
            Self::SpotOffTheList => "spot_off_the_list",
            Self::Expired => "expired",
            Self::NoClosingTime => "no_closing_time",
            Self::NoUsablePrice => "no_usable_price",
            Self::SidesTooFarApart => "sides_too_far_apart",
            Self::SpotStopped => "spot_stopped",
            Self::PriceImpossible => "price_impossible",
            Self::NoYesterday => "no_yesterday",
            Self::NotWorkedOut => "not_worked_out",
        }
    }

    /// The same in plain words, for a page.
    #[must_use]
    pub const fn plain(self) -> &'static str {
        match self {
            Self::NotWatched => "we do not listen to this one",
            Self::NoPacketYet => "no update yet today",
            Self::NoTradeToday => "no trade today",
            Self::NoOpenInterest => "no open interest reported",
            Self::NoSpot => "no price for the share or index yet",
            Self::SpotOffTheList => "the price is outside the listed strikes",
            Self::Expired => "this contract has ended",
            Self::NoClosingTime => "we do not know when this contract stops today",
            Self::NoUsablePrice => "no recent trade and no buyer and seller price",
            Self::SidesTooFarApart => "no recent trade, and buyer and seller are too far apart",
            Self::SpotStopped => "the share or index price had stopped",
            Self::PriceImpossible => "the price does not fit this strike",
            Self::NoYesterday => "no number from the last session",
            Self::NotWorkedOut => "not worked out yet",
        }
    }
}

/// A worked-out number, or why there is none.
pub type Known<T> = Result<T, Unknown>;

/// What Dhan last said about a contract's open interest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpenInterest {
    /// No Full packet has arrived today.
    #[default]
    NotHeard,
    /// Dhan sent 0, which it sends both for "blank" and for an empty strike.
    NoneReported,
    /// This many shares.
    Held(u32),
}

impl OpenInterest {
    /// What one Full packet's field says.
    #[must_use]
    pub const fn from_wire(shares: u32) -> Self {
        if shares == 0 {
            Self::NoneReported
        } else {
            Self::Held(shares)
        }
    }

    /// The number, when there is one.
    #[must_use]
    pub const fn held(self) -> Option<u32> {
        match self {
            Self::Held(n) => Some(n),
            Self::NotHeard | Self::NoneReported => None,
        }
    }

    /// Whether Dhan has said anything today, 0 included.
    #[must_use]
    pub const fn heard(self) -> bool {
        !matches!(self, Self::NotHeard)
    }
}

/// One listed contract at the moment the picture was taken.
#[derive(Debug, Clone, PartialEq)]
pub struct ChainRow {
    /// Dhan's id. Unique only together with `segment`.
    pub security_id: u64,
    /// Wire segment byte.
    pub segment: u8,
    /// tickvault's own name, as the candles carry it
    /// (`NIFTY-29Dec2026-24500-CE`).
    pub contract: Arc<str>,
    pub leg: OptionLeg,
    pub strike_paise: i64,
    pub expiry_ymd: u32,
    /// Units in one lot; `None` when the file gave none.
    pub lot: Option<u32>,
    /// The last after-close check found the lot does not fit what traded.
    pub lot_in_doubt: bool,
    /// Whether it is on one of our sockets.
    pub watched: bool,

    /// Last traded price, when it traded today.
    pub last_paise: Option<i64>,
    /// When that trade happened, IST epoch seconds.
    pub last_trade_ist_secs: Option<i64>,
    pub bid_paise: Option<i64>,
    pub ask_paise: Option<i64>,
    pub open_interest: OpenInterest,
    /// Open interest now less the last one of the previous session.
    pub open_interest_change: Known<i64>,
    /// Shares traded today.
    pub day_volume: Option<u32>,
    /// When the newest packet arrived, IST epoch nanoseconds.
    pub updated_ist_ns: Option<i64>,
    /// The share's or index's price at that same moment. A quiet option's old
    /// price belongs with this, not with the spot of now.
    pub spot_then_paise: Option<i64>,

    /// In, at or out of the money against the group's spot.
    pub class: Moneyness,
    /// Listed strikes from the money for THIS leg: into the money negative,
    /// out of it positive (brutex `costs::moneyness_steps`).
    pub steps_from_money: Option<i32>,
    /// Listed strikes above the at-the-money strike, the same for a call and
    /// a put (brutex `costs::atm_offset`).
    pub steps_above_money: Option<i32>,
    /// The count along the listed strikes and the count on the fixed grid
    /// (where the underlying has one) disagree. The listed strikes win.
    pub differs_from_grid: bool,

    pub greeks: Known<Greeks>,
    /// Who started the trades of the minute just closed.
    pub flow: Known<FlowMinute>,
}

impl ChainRow {
    /// Whole seconds since the newest packet. `None` with no packet. O(1).
    #[must_use]
    pub const fn age_secs(&self, now_ist_ns: i64) -> Option<i64> {
        match self.updated_ist_ns {
            Some(at) => {
                let ns = now_ist_ns.saturating_sub(at);
                Some(if ns > 0 { ns / 1_000_000_000 } else { 0 })
            }
            None => None,
        }
    }

    /// Whether the newest packet is more than `limit_secs` old. No packet is
    /// not "old": it is unknown. O(1).
    #[must_use]
    pub const fn is_old(&self, now_ist_ns: i64, limit_secs: u32) -> bool {
        match self.updated_ist_ns {
            // APPROVED: a lossless u32 to i64 widening; `From` is not const.
            Some(at) => now_ist_ns.saturating_sub(at) > limit_secs as i64 * 1_000_000_000,
            None => false,
        }
    }
}

/// One underlying and expiry.
#[derive(Debug, Clone, PartialEq)]
pub struct ChainGroup {
    /// The name as Dhan's file spells it.
    pub underlying: Arc<str>,
    /// `(security_id, segment)` of the share or index, when it is known.
    pub underlying_key: Option<(u64, u8)>,
    pub option_segment: u8,
    pub kind: DerivativeKind,
    pub expiry_ymd: u32,
    /// When the contracts stop trading for good, IST epoch seconds.
    pub ends_ist_secs: Known<i64>,
    pub spot_paise: Option<i64>,
    /// When the spot last traded, IST epoch seconds.
    pub spot_trade_ist_secs: Option<i64>,
    /// The listed strike nearest the spot; a tie takes the higher one.
    pub at_the_money_paise: Known<i64>,
    pub strikes_listed: u32,
    pub contracts_listed: u32,
    pub contracts_watched: u32,
    pub pcr: Pcr,
    /// One point a minute since this process started today.
    pub history: Arc<[DayPoint]>,
    /// This group's part of [`ChainSnapshot::rows`].
    pub rows: Range<usize>,
}

/// The whole chain at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct ChainSnapshot {
    /// Start of the minute just closed, IST epoch seconds.
    pub minute_ist_secs: i64,
    /// When it was put together, IST epoch nanoseconds.
    pub built_ist_ns: i64,
    /// When this process heard the first option packet of the day.
    pub since_ist_ns: Option<i64>,
    /// Packets the hand-over ring had no room for, since the start.
    pub packets_missed: u64,
    /// Contracts on a socket that today's file does not place.
    pub unplaced: u32,
    /// `[option_chain] old_after_secs`.
    pub old_after_secs: u32,
    /// Indices first, then shares, by name and expiry.
    pub groups: Vec<ChainGroup>,
    /// Every group's contracts, lowest strike first, the call before the put.
    pub rows: Vec<ChainRow>,
}

impl ChainSnapshot {
    /// The contracts of one group. O(1).
    #[must_use]
    pub fn rows_of(&self, group: &ChainGroup) -> &[ChainRow] {
        self.rows.get(group.rows.clone()).unwrap_or(&[])
    }

    /// The group of a name, and of one expiry when it is given; the nearest
    /// expiry otherwise. O(groups), a few hundred.
    #[must_use]
    pub fn group_named(&self, underlying: &str, expiry_ymd: Option<u32>) -> Option<&ChainGroup> {
        self.groups
            .iter()
            .filter(|g| &*g.underlying == underlying)
            .filter(|g| expiry_ymd.is_none_or(|e| e == g.expiry_ymd))
            .min_by_key(|g| g.expiry_ymd)
    }
}

type PublishedChain = (Arc<ChainSnapshot>, Arc<FlowDay>, u64);

static PUBLISH_SEQ: Mutex<u64> = Mutex::new(0);
static LATEST: ArcSwapOption<PublishedChain> = ArcSwapOption::const_empty();

/// Makes `snapshot` the picture every reader sees (one pointer swap), after
/// adding its minute to the day's order flow ([`flow::day`], O(rows)).
///
/// Publishes `(snapshot, day, publish_seq)` atomically into one slot so
/// readers calling [`latest_option_chain_with_day`] never observe a torn pair.
pub fn publish_option_chain(snapshot: Arc<ChainSnapshot>) {
    let mut seq = PUBLISH_SEQ.lock().unwrap_or_else(PoisonError::into_inner);
    flow::day::keep_minute(&snapshot);
    let day = flow::day::latest_flow_day().unwrap_or_default();
    *seq = seq.saturating_add(1);
    LATEST.store(Some(Arc::new((snapshot, day, *seq))));
}

/// The newest picture, `None` until the first one of this process. After the
/// close it is the day's last one; read its own times, never assume today.
/// One lock-free load, O(1).
#[must_use]
pub fn latest_option_chain() -> Option<Arc<ChainSnapshot>> {
    LATEST
        .load()
        .as_deref()
        .map(|(snapshot, _, _)| Arc::clone(snapshot))
}

/// The newest picture paired atomically with its matching [`FlowDay`] and
/// strictly monotonic publish sequence, `None` until the first publication of
/// this process. One lock-free load, O(1).
#[must_use]
pub fn latest_option_chain_with_day() -> Option<(Arc<ChainSnapshot>, Arc<FlowDay>, u64)> {
    LATEST
        .load()
        .as_deref()
        .map(|(snapshot, day, seq)| (Arc::clone(snapshot), Arc::clone(day), *seq))
}

/// A row with nothing known, for tests here and in the crates that read rows
/// (feature `test-support`).
#[cfg(any(test, feature = "test-support"))]
#[must_use]
// TEST-EXEMPT: a test fixture itself, used by the tests below.
pub fn blank_row(security_id: u64, strike_paise: i64, leg: OptionLeg) -> ChainRow {
    ChainRow {
        security_id,
        segment: 2,
        contract: Arc::from(format!("TEST-{strike_paise}-{}", leg.as_str())),
        leg,
        strike_paise,
        expiry_ymd: 20_261_229,
        lot: None,
        lot_in_doubt: false,
        watched: true,
        last_paise: None,
        last_trade_ist_secs: None,
        bid_paise: None,
        ask_paise: None,
        open_interest: OpenInterest::NotHeard,
        open_interest_change: Err(Unknown::NoYesterday),
        day_volume: None,
        updated_ist_ns: None,
        spot_then_paise: None,
        class: Moneyness::Unknown,
        steps_from_money: None,
        steps_above_money: None,
        differs_from_grid: false,
        greeks: Err(Unknown::NotWorkedOut),
        flow: Err(Unknown::NotWorkedOut),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    const NS: i64 = 1_000_000_000;

    fn group(name: &str, expiry_ymd: u32, rows: Range<usize>) -> ChainGroup {
        ChainGroup {
            underlying: Arc::from(name),
            underlying_key: None,
            option_segment: 2,
            kind: DerivativeKind::Stock,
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
        }
    }

    fn snapshot() -> ChainSnapshot {
        ChainSnapshot {
            minute_ist_secs: 0,
            built_ist_ns: 0,
            since_ist_ns: None,
            packets_missed: 0,
            unplaced: 0,
            old_after_secs: 5,
            groups: vec![
                group("NIFTY", 20_270_105, 0..1),
                group("NIFTY", 20_261_229, 1..2),
                group("TCS", 20_261_229, 5..9),
            ],
            rows: vec![
                blank_row(1, 100, OptionLeg::Ce),
                blank_row(2, 100, OptionLeg::Pe),
            ],
        }
    }

    #[test]
    fn test_every_reason_has_its_own_label_and_words() {
        let labels: HashSet<&str> = Unknown::ALL.iter().map(|u| u.as_str()).collect();
        let words: HashSet<&str> = Unknown::ALL.iter().map(|u| u.plain()).collect();
        assert_eq!(labels.len(), Unknown::ALL.len());
        assert_eq!(words.len(), Unknown::ALL.len());
    }

    #[test]
    fn test_from_wire_held_and_heard_keep_zero_apart_from_silence() {
        assert_eq!(OpenInterest::from_wire(0), OpenInterest::NoneReported);
        assert_eq!(OpenInterest::from_wire(7).held(), Some(7));
        assert_eq!(OpenInterest::NoneReported.held(), None);
        assert_eq!(OpenInterest::default().held(), None);
        assert!(OpenInterest::NoneReported.heard());
        assert!(!OpenInterest::default().heard());
    }

    #[test]
    fn test_age_secs_and_is_old_at_the_limit() {
        let mut row = blank_row(1, 100, OptionLeg::Ce);
        assert_eq!(row.age_secs(9 * NS), None);
        assert!(!row.is_old(i64::MAX, 5), "no packet is unknown, not old");
        row.updated_ist_ns = Some(10 * NS);
        assert_eq!(row.age_secs(15 * NS + 999_999_999), Some(5));
        assert!(!row.is_old(15 * NS, 5), "exactly the limit is not over it");
        assert!(row.is_old(15 * NS + 1, 5));
        // A clock that stepped back gives 0, never a negative age.
        assert_eq!(row.age_secs(0), Some(0));
        assert!(!row.is_old(i64::MIN, 0));
    }

    #[test]
    fn test_group_named_takes_the_nearest_expiry_and_rows_of_never_panics() {
        let s = snapshot();
        let nearest = s.group_named("NIFTY", None).expect("listed");
        assert_eq!(nearest.expiry_ymd, 20_261_229);
        assert_eq!(s.rows_of(nearest)[0].security_id, 2);
        let named = s.group_named("NIFTY", Some(20_270_105)).expect("listed");
        assert_eq!(s.rows_of(named)[0].security_id, 1);
        assert!(s.group_named("NIFTY", Some(1)).is_none());
        assert!(s.group_named("nifty", None).is_none());
        // A range outside the rows is empty, not a crash.
        assert!(s.rows_of(&s.groups[2]).is_empty());
    }

    static TEST_PUBLISH_SERIALIZE: Mutex<()> = Mutex::new(());

    #[test]
    fn test_publish_option_chain_reaches_latest_option_chain_keep_minute_and_latest_flow_day() {
        let _guard = TEST_PUBLISH_SERIALIZE
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut s = snapshot();
        s.rows[0].flow = Ok(FlowMinute {
            buyer: 65,
            seller: 0,
            not_known: 0,
        });
        let s = Arc::new(s);
        publish_option_chain(Arc::clone(&s));
        assert!(latest_option_chain().is_some_and(|held| Arc::ptr_eq(&held, &s)));
        let day = flow::day::latest_flow_day().expect("just published");
        assert_eq!(day.line_of(1, 2).len(), 1);
    }

    #[test]
    fn test_latest_option_chain_with_day_publishes_atomic_pair_and_monotonic_seq() {
        let _guard = TEST_PUBLISH_SERIALIZE
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut s1 = snapshot();
        s1.built_ist_ns = 1_000;
        s1.rows[0].flow = Ok(FlowMinute {
            buyer: 65,
            seller: 0,
            not_known: 0,
        });
        let s1 = Arc::new(s1);
        publish_option_chain(Arc::clone(&s1));
        let (got_s1, got_d1, seq1) = latest_option_chain_with_day().expect("published pair 1");
        assert!(Arc::ptr_eq(&got_s1, &s1));
        assert!(Arc::ptr_eq(
            &got_d1,
            &flow::day::latest_flow_day().expect("flow day 1")
        ));
        assert!(seq1 >= 1);
        assert_eq!(got_d1.line_of(1, 2).len(), 1);

        let mut s2 = snapshot();
        s2.built_ist_ns = 2_000;
        s2.rows[0].flow = Ok(FlowMinute {
            buyer: 65,
            seller: 0,
            not_known: 0,
        });
        let s2 = Arc::new(s2);
        publish_option_chain(Arc::clone(&s2));
        let (got_s2, got_d2, seq2) = latest_option_chain_with_day().expect("published pair 2");
        assert!(Arc::ptr_eq(&got_s2, &s2));
        assert!(Arc::ptr_eq(
            &got_d2,
            &flow::day::latest_flow_day().expect("flow day 2")
        ));
        assert_eq!(seq2, seq1 + 1);
        assert!(!Arc::ptr_eq(&got_s1, &got_s2));
        assert!(!Arc::ptr_eq(&got_d1, &got_d2));
        assert!(latest_option_chain().is_some_and(|held| Arc::ptr_eq(&held, &s2)));
    }
}
