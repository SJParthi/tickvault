//! The official closing price on a post-close trade (owner, 2026-12-24:
//! "Official closing price" ends each stock's last candle).
//!
//! After the cash close Dhan sends each stock again with the last price AND
//! the `close` field set to today's official close. Two forms, measured on
//! 2026-12-22, 23 and 24 (744, 743 and 744 `NSE_EQ` stocks):
//!
//! 1. Under the last trade's own second and day volume (715, 706 and 727
//!    stocks). The fold needs no special case: the packet belongs to the
//!    second of the last trade, so it moves the close of the bar holding that
//!    trade, in every timeframe, open or sealed.
//! 2. On a trade of the 15:50 to 16:00 post-close session, which happens at
//!    the official price only. 13, 10 and 5 stocks a day, whose last real
//!    trade was at another price, showed the official close in this form
//!    only. Its trade second is outside the candle window, so the fold refused
//!    it and those stocks stayed at the last real trade.
//!    This module hands it to the fold in form 1.

use super::*;
use crate::candles::aggregator_cell::close_field_is_todays;

/// `true` when a packet whose trade is outside the candle window carries the
/// official close of a cash stock. `BSE_EQ` by analogy: none was in the data.
/// O(1): one compare for almost every packet.
#[inline]
pub(super) fn is_post_close_official(tick: &ParsedTick) -> bool {
    close_field_is_todays(tick)
        && (tick.exchange_segment_code == EXCHANGE_SEGMENT_NSE_EQ
            || tick.exchange_segment_code == EXCHANGE_SEGMENT_BSE_EQ)
}

impl MultiTfAggregator {
    /// Folds `tick`'s price at the second and day volume of the stock's last
    /// trade of the same day THIS process received, so it ends the last bar of
    /// every timeframe under the ordinary amendment, replay and restart rules.
    /// When a socket outage hid later trades, that bar is an earlier one: the
    /// packet cannot show it, and neither can silence, because the stocks this
    /// is for send nothing from their last trade to 15:50. The post-close volume
    /// goes to no bar. A stock with no trade in the candle window that day
    /// keeps no bar, and the packet still reads `out_of_session`, so its raw
    /// row is routed as before.
    ///
    /// # Complexity
    /// One hash probe plus one ordinary fold, O([`TF_COUNT`]), no allocation.
    /// Only on post-close packets of cash stocks.
    #[cold]
    pub(super) fn end_day_at_post_close_price<F>(
        &mut self,
        feed: Feed,
        tick: &ParsedTick,
        fold_secs: u32,
        on_seal: F,
    ) -> ConsumeStats
    where
        F: FnMut(Feed, u64, u8, TfIndex, LiveCandleState),
    {
        let last_trade = self
            .lookup(feed, tick.security_id, tick.exchange_segment_code)
            .and_then(|idx| self.slots.get(idx))
            .filter(|slot| {
                slot.volume_baseline_seeded
                    && slot.last_trade_ts / SECS_PER_DAY == fold_secs / SECS_PER_DAY
                    // The second pass can never come back here.
                    && slot.last_trade_ts != fold_secs
            })
            .map(|slot| (slot.last_trade_ts, slot.last_cumulative));
        let stats = match last_trade {
            Some((trade_secs, cumulative)) => {
                // The fold clock IS the exchange stamp (`fold_clock_ist_secs`).
                let at_last_trade = ParsedTick {
                    exchange_timestamp: trade_secs,
                    ..*tick
                };
                self.consume_tick(feed, &at_last_trade, Some(cumulative), on_seal)
            }
            None => ConsumeStats::default(),
        };
        ConsumeStats {
            out_of_session: true,
            ..stats
        }
    }
}
