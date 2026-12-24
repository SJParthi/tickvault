#![cfg(test)]
//! Tests of [`super`]: the pass, the minute and the refreshes.

use super::fixture::{NIFTY_IDS, NS, chain, facts, packet, ten, today, watched};
use super::tap::ChainTap;
use super::*;
use tickvault_common::option_chain::Unknown;
use tickvault_core::websocket::frame_ring::{FrameRingSender, frame_ring};

const EXPIRY: u32 = 20_261_229;

fn config() -> ApplicationConfig {
    use figment::Figment;
    use figment::providers::{Format, Toml};
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
    Figment::new()
        .merge(Toml::file(path))
        .extract()
        .expect("config/base.toml must parse")
}

#[derive(Default)]
struct Fake {
    facts: Option<Arc<ContractFactsDay>>,
    moved: Option<Vec<ContractKey>>,
    spot: Option<i64>,
    /// When it last traded; 10:00:00 unless said.
    spot_traded: Option<i64>,
}

impl Sources for Fake {
    fn facts(&self, day: NaiveDate) -> Option<Arc<ContractFactsDay>> {
        self.facts.clone().filter(|f| f.day == day)
    }
    fn moved_watch_list(&mut self) -> Option<Vec<ContractKey>> {
        self.moved.take()
    }
    fn owner(&self, _option: ContractKey) -> Option<ContractKey> {
        Some((13, 0))
    }
    fn spot(&self, key: ContractKey) -> Option<Spot> {
        assert_eq!(key, (13, 0));
        self.spot.map(|paise| Spot {
            paise,
            trade_ist_secs: self.spot_traded.unwrap_or_else(ten),
        })
    }
    fn yesterday(&self, _day: NaiveDate) -> Option<Arc<YesterdayOpenInterest>> {
        None
    }
}

fn nifty() -> Arc<ContractFactsDay> {
    let rows = chain(
        "OPTIDX",
        "NIFTY",
        EXPIRY,
        &[2_400_000, 2_405_000],
        NIFTY_IDS,
    );
    Arc::new(facts(&rows))
}

fn worker() -> (FrameRingSender<ChainPacket>, Worker) {
    let (tx, rx) = frame_ring(64);
    (tx, Worker::new(rx, &config()))
}

fn pass(w: &mut Worker, sources: &mut Fake, secs: i64) -> Option<ChainSnapshot> {
    w.pass(secs * NS, 3, sources, || {})
}

#[test]
fn test_pass_makes_one_picture_a_minute_two_seconds_after_it_ends() {
    let (tx, mut w) = worker();
    let mut s = Fake {
        facts: Some(nifty()),
        moved: Some(watched(&[NIFTY_IDS])),
        spot: Some(2_400_000),
        ..Fake::default()
    };
    tx.try_send(packet(NIFTY_IDS, ten() - 1, 100.0, 650))
        .expect("room");
    assert!(pass(&mut w, &mut s, ten()).is_none(), "too soon");
    assert!(pass(&mut w, &mut s, ten() + 1).is_none(), "too soon");
    let first = pass(&mut w, &mut s, ten() + 2).expect("the minute to 10:00");
    assert_eq!(first.minute_ist_secs, ten() - 60);
    assert_eq!((first.packets_missed, first.old_after_secs), (3, 5));
    assert_eq!(first.rows.len(), 4);
    assert_eq!(first.rows[0].last_paise, Some(10_000));
    assert!(pass(&mut w, &mut s, ten() + 3).is_none(), "once a minute");
    // Nothing arrived in the next minute: the old picture stays, and ages.
    assert!(pass(&mut w, &mut s, ten() + 62).is_none());
    tx.try_send(packet(NIFTY_IDS, ten() + 100, 101.0, 700))
        .expect("room");
    let next = pass(&mut w, &mut s, ten() + 122).expect("a packet arrived");
    assert_eq!(next.minute_ist_secs, ten() + 60);
}

#[test]
fn test_pass_waits_for_the_contract_file_and_keeps_what_arrived_before_it() {
    let (tx, mut w) = worker();
    let mut s = Fake {
        moved: Some(watched(&[NIFTY_IDS])),
        spot: Some(2_400_000),
        ..Fake::default()
    };
    tx.try_send(packet(NIFTY_IDS, ten(), 100.0, 650))
        .expect("room");
    assert!(pass(&mut w, &mut s, ten() + 2).is_none(), "no file yet");
    // A restart in the middle of the day reads the file a moment later.
    s.facts = Some(nifty());
    let picture = pass(&mut w, &mut s, ten() + 62).expect("the file is here");
    assert_eq!(picture.rows[0].last_paise, Some(10_000));
    assert_eq!(picture.rows[1].greeks, Err(Unknown::NotWatched));
}

#[test]
fn test_refresh_layout_follows_the_sockets_and_a_new_file() {
    let (_tx, mut w) = worker();
    let mut s = Fake {
        facts: Some(nifty()),
        moved: Some(watched(&[NIFTY_IDS])),
        spot: None,
        ..Fake::default()
    };
    let first = pass(&mut w, &mut s, ten() + 2).expect("a new list to show");
    assert_eq!(first.groups[0].contracts_watched, 1);
    s.moved = Some(watched(&[NIFTY_IDS, NIFTY_IDS + 1]));
    let more = pass(&mut w, &mut s, ten() + 62).expect("the sockets changed");
    assert_eq!(more.groups[0].contracts_watched, 2);
    // A rewritten file is a new table; the same one is not built again.
    assert!(pass(&mut w, &mut s, ten() + 122).is_none());
    s.facts = Some(nifty());
    assert!(pass(&mut w, &mut s, ten() + 182).is_some());
    // The lane is gone: nothing is listened to, so there is nothing to show.
    s.moved = Some(Vec::new());
    assert!(pass(&mut w, &mut s, ten() + 242).is_none());
}

#[test]
fn test_pass_over_midnight_starts_empty() {
    let (tx, mut w) = worker();
    let mut s = Fake {
        facts: Some(nifty()),
        moved: Some(watched(&[NIFTY_IDS])),
        spot: Some(2_400_000),
        ..Fake::default()
    };
    tx.try_send(packet(NIFTY_IDS, ten(), 100.0, 650))
        .expect("room");
    assert!(pass(&mut w, &mut s, ten() + 2).is_some());
    let next_day = ten() + 86_400;
    assert!(pass(&mut w, &mut s, next_day + 2).is_none());
    assert!(w.keeper.reading((NIFTY_IDS, 2)).is_none());
}

/// Shares that arrive just before a picture is made belong to the minute after
/// it, and are shown even when nothing else arrives in that minute.
#[test]
fn test_pass_shows_the_last_shares_in_their_own_minute() {
    let (tx, mut w) = worker();
    let mut s = Fake {
        facts: Some(nifty()),
        moved: Some(watched(&[NIFTY_IDS])),
        spot: Some(2_400_000),
        ..Fake::default()
    };
    let send = |at: i64, volume: u32| {
        tx.try_send(packet(NIFTY_IDS, at, 100.0, volume))
            .expect("room");
    };
    send(ten() - 70, 650);
    assert!(pass(&mut w, &mut s, ten() - 58).is_some());
    send(ten() - 10, 715);
    send(ten() + 1, 845);
    let total = |s: &ChainSnapshot| s.rows[0].flow.map(|f| f.total());
    let first = pass(&mut w, &mut s, ten() + 2).expect("the minute to 10:00");
    assert_eq!((first.minute_ist_secs, total(&first)), (ten() - 60, Ok(65)));
    let next = pass(&mut w, &mut s, ten() + 62).expect("the shares kept back");
    assert_eq!((next.minute_ist_secs, total(&next)), (ten(), Ok(130)));
    assert!(pass(&mut w, &mut s, ten() + 122).is_none(), "all was shown");
}

/// A frame is shed while an older one waits: the older one is read with the
/// moved count, and the trade after the gap must still not get a side.
#[test]
fn test_pass_gives_no_side_across_a_loss_noticed_early() {
    let (tx, mut w) = worker();
    let mut s = Fake {
        facts: Some(nifty()),
        moved: Some(watched(&[NIFTY_IDS])),
        spot: Some(2_400_000),
        ..Fake::default()
    };
    tx.try_send(packet(NIFTY_IDS, ten() - 70, 100.0, 650))
        .expect("room");
    assert!(pass(&mut w, &mut s, ten() - 58).is_some());
    // Bid 99.50, ask 100.50; then a trade at 100.50 a second later.
    for (at, last, volume) in [(ten() - 20, 100.0, 650), (ten() - 19, 100.5, 715)] {
        let mut p = packet(NIFTY_IDS, at, last, volume);
        p.loss_seq = 1;
        tx.try_send(p).expect("room");
    }
    assert!(pass(&mut w, &mut s, ten() - 18).is_none());
    let picture = pass(&mut w, &mut s, ten() + 2).expect("a picture");
    let flow = picture.rows[0].flow.expect("a whole minute");
    assert_eq!((flow.buyer, flow.seller, flow.not_known), (0, 0, 65));
}

/// The share was silent for over a minute when the option's packet came and
/// traded again before the picture: its old price is not that packet's.
#[test]
fn test_pass_pairs_no_packet_with_a_spot_that_had_stopped() {
    let (tx, mut w) = worker();
    let mut s = Fake {
        facts: Some(nifty()),
        moved: Some(watched(&[NIFTY_IDS])),
        spot: Some(2_400_000),
        ..Fake::default()
    };
    tx.try_send(packet(NIFTY_IDS, ten() + 60, 100.0, 650))
        .expect("room");
    assert!(pass(&mut w, &mut s, ten() + 61).is_none());
    let held = |w: &Worker| w.keeper.reading((NIFTY_IDS, 2)).and_then(|r| r.spot_paise);
    assert_eq!(held(&w), Some(2_400_000), "60 seconds is still its price");
    tx.try_send(packet(NIFTY_IDS, ten() + 61, 100.0, 650))
        .expect("room");
    let _ = pass(&mut w, &mut s, ten() + 62);
    assert_eq!(held(&w), None);
    s.spot_traded = Some(ten() + 110);
    let picture = pass(&mut w, &mut s, ten() + 122).expect("a picture");
    assert_eq!(picture.rows[0].spot_then_paise, None);
    assert!(picture.rows[0].greeks.is_err());
}

/// The live readers answer nothing, and do not fail, before the lane starts.
#[test]
fn test_live_sources_before_the_lane_know_nothing() {
    let mut live = LiveSources::default();
    live.refresh();
    assert!(live.spot((13, 0)).is_none());
    assert!(live.spot((13, 6)).is_none(), "no such segment");
    assert!(live.owner((1, 6)).is_none());
    let long_ago = NaiveDate::from_ymd_opt(2001, 1, 1).expect("a date");
    assert!(live.facts(long_ago).is_none());
    assert!(live.yesterday(long_ago).is_none());
}

/// From the wire to the picture, through the real tap.
#[test]
fn test_tap_to_picture() {
    use tickvault_common::tick_types::ParsedTick;
    let tap = ChainTap::new();
    let rx = tap.arm(8).expect("armed once");
    let mut w = Worker::new(rx, &config());
    let mut full = vec![0u8; 162];
    full[0] = 8;
    full[74..78].copy_from_slice(&99.5f32.to_le_bytes());
    full[78..82].copy_from_slice(&100.5f32.to_le_bytes());
    let utc_ns = (ten() - 19_800) * NS;
    let tick = ParsedTick {
        security_id: NIFTY_IDS,
        exchange_segment_code: 2,
        last_traded_price: 100.0,
        exchange_timestamp: u32::try_from(ten()).expect("a time"),
        volume: 650,
        open_interest: 1_300,
        ..ParsedTick::default()
    };
    tap.offer(&full, &tick, utc_ns);
    let mut s = Fake {
        facts: Some(nifty()),
        moved: Some(watched(&[NIFTY_IDS])),
        spot: Some(2_400_000),
        ..Fake::default()
    };
    let picture = pass(&mut w, &mut s, ten() + 2).expect("a picture");
    let row = &picture.rows[0];
    assert_eq!((row.bid_paise, row.ask_paise), (Some(9_950), Some(10_050)));
    assert_eq!(row.steps_from_money, Some(0));
    assert_eq!(row.updated_ist_ns, Some(ten() * NS));
    assert_eq!(picture.minute_ist_secs, ten() - 60);
    assert_eq!(ist_day_date(ten() / SECS_PER_DAY), Some(today()));
}
