//! The paper chain with `[price_bands]` on: the band reaches the limit, the
//! fill and the rows.

use super::*;
use crate::price_bands::paper::PaperPriceLimits;
use crate::price_bands::{DayLimits, REASON_BAND_UNKNOWN};
use tickvault_common::price_bands_config::PriceBandsConfig;
use tickvault_trading::brutex_host::price_limits::ContractBand;

/// A chain whose one contract may trade between Rs 90 and `upper_paise`
/// (`None` = no band is known for it).
fn banded_chain(upper_paise: Option<i64>) -> LiveFillChain<Recorder> {
    let gate = crate::price_bands::default_gate();
    gate.configure(&PriceBandsConfig {
        check_daily_band: true,
        ..PriceBandsConfig::default()
    });
    let bands = upper_paise
        .and_then(|upper| ContractBand::checked(9_000, upper, 5))
        .map(|band| ((key().security_id, ExchangeSegment::NseEquity), band))
        .into_iter()
        .collect();
    gate.publish_day(DayLimits {
        day: DAY / 86_400,
        bands: Some(bands),
        watched: None,
    });
    let mut c = chain(emitting(), true);
    c.price_limits = PaperPriceLimits::new(gate, 1, DAY / 86_400);
    c
}

/// Decides on the 09:16 candle (Rs 101), then trades at `after` until the
/// fill window is over.
fn run(mut c: LiveFillChain<Recorder>, after: f32) -> Vec<ChainOutput> {
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 120, 0), rising, 1_000);
    f.drive(&mut c, (OPEN + 120, OPEN + 181, 4), |_| after, 1_000);
    f.out
}

#[test]
fn test_paper_buy_never_fills_at_or_above_the_highest_legal_price() {
    // Room under the band: filled, at or below it.
    let x = executions(&run(banded_chain(Some(10_200)), 101.0)).remove(0);
    assert!(x.filled_qty > 0);
    assert!((x.limit_price - 102.0).abs() < 1e-9);
    assert!(x.avg_price_paise.is_some_and(|p| p <= 10_200));

    // The price then sticks at the band: only buyers, nothing is filled.
    let x = executions(&run(banded_chain(Some(10_200)), 102.0)).remove(0);
    assert_eq!((x.filled_qty, x.avg_price_paise), (0, None));

    // Without the band the same trades would have filled.
    let x = executions(&run(chain(emitting(), true), 102.0)).remove(0);
    assert!(x.filled_qty > 0);
}

#[test]
fn test_paper_entry_with_no_band_is_refused_with_its_reason() {
    let out = run(banded_chain(None), 101.0);
    assert!(executions(&out).is_empty());
    assert!(events(&out).contains(&(
        LiveOrderEventKind::Reject,
        1,
        Some(REASON_BAND_UNKNOWN.to_owned())
    )));
}

#[test]
fn test_built_row_says_which_band_was_used() {
    let out = run(banded_chain(Some(10_200)), 101.0);
    let built = events(&out)
        .into_iter()
        .find(|e| e.0 == LiveOrderEventKind::Built)
        .expect("a Built row");
    assert_eq!(built.2.as_deref(), Some("band_paise=9000..10200"));
}
