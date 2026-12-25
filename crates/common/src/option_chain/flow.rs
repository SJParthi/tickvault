//! Who started the trades: the buyer, the seller, or not known.
//!
//! Dhan does not say who started a trade, so the third number is part of the
//! answer: `buyer + seller + not_known` is the whole volume. The rule that
//! decides, and how often it cannot, are in
//! `crates/app/src/option_chain/flow.rs`. The day's minutes are in [`day`].

pub mod day;

/// Shares traded, by who started the trade.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FlowMinute {
    /// Bought by someone who took the seller's price.
    pub buyer: u32,
    /// Sold by someone who took the buyer's price.
    pub seller: u32,
    pub not_known: u32,
}

impl FlowMinute {
    /// All the shares. O(1).
    #[must_use]
    pub const fn total(self) -> u64 {
        // APPROVED: lossless u32 to u64 widenings; `From` is not const.
        self.buyer as u64 + self.seller as u64 + self.not_known as u64
    }

    /// The same shares, with a side only when it is whole lots. The wire has
    /// 16 bits for a trade's size, so one over 65,535 shares comes smaller than
    /// it was. With no lot nothing changes. O(1).
    #[must_use]
    pub fn in_whole_lots(self, lot: Option<u32>) -> Self {
        let whole = |n: u32| lot.is_none_or(|l| l == 0 || n.is_multiple_of(l));
        if whole(self.buyer) && whole(self.seller) {
            return self;
        }
        let combined = u64::from(self.not_known)
            .saturating_add(u64::from(self.buyer))
            .saturating_add(u64::from(self.seller));
        Self {
            buyer: 0,
            seller: 0,
            not_known: u32::try_from(combined).unwrap_or(u32::MAX),
        }
    }

    /// Buyer-started less seller-started shares. What is not known is in
    /// neither. O(1).
    #[must_use]
    pub const fn difference(self) -> i64 {
        // APPROVED: lossless u32 to i64 widenings; `From` is not const.
        self.buyer as i64 - self.seller as i64
    }
}

/// The same three counts over many minutes or many contracts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FlowTotal {
    pub buyer: u64,
    pub seller: u64,
    pub not_known: u64,
}

impl FlowTotal {
    /// Adds one minute. O(1).
    pub fn add(&mut self, m: FlowMinute) {
        self.buyer = self.buyer.saturating_add(u64::from(m.buyer));
        self.seller = self.seller.saturating_add(u64::from(m.seller));
        self.not_known = self.not_known.saturating_add(u64::from(m.not_known));
    }

    /// All the shares. O(1).
    #[must_use]
    pub const fn all(self) -> u64 {
        self.buyer
            .saturating_add(self.seller)
            .saturating_add(self.not_known)
    }

    /// Of every 1,000 shares, how many have a known side, rounded down.
    /// `None` when nothing traded. O(1).
    #[must_use]
    pub fn known_per_thousand(self) -> Option<u32> {
        let all = u128::from(self.all());
        let known = u128::from(self.buyer.saturating_add(self.seller));
        (known * 1_000)
            .checked_div(all)
            .and_then(|n| u32::try_from(n).ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_total_and_difference_count_what_is_not_known_and_cannot_overflow() {
        let m = u32::MAX;
        let all = FlowMinute {
            buyer: m,
            seller: m,
            not_known: m,
        };
        assert_eq!(all.total(), 3 * u64::from(m));
        assert_eq!(all.difference(), 0);
        assert_eq!(FlowMinute::default().total(), 0);
        let sold = FlowMinute {
            seller: m,
            ..FlowMinute::default()
        };
        assert_eq!(sold.difference(), -i64::from(m));
    }

    #[test]
    fn test_in_whole_lots_gives_no_side_to_a_size_that_wrapped() {
        let of = |buyer, seller, not_known| FlowMinute {
            buyer,
            seller,
            not_known,
        };
        // 72,000 shares in one trade come as 6,464.
        let wrapped = of(6_464, 0, 65_536);
        assert_eq!(wrapped.in_whole_lots(Some(8_000)), of(0, 0, 72_000));
        assert_eq!(wrapped.in_whole_lots(None), wrapped);
        assert_eq!(wrapped.in_whole_lots(Some(0)), wrapped);
        let sold = of(8_000, 1, 0);
        assert_eq!(sold.in_whole_lots(Some(8_000)), of(0, 0, 8_001));
        let right = of(16_000, 8_000, 5);
        assert_eq!(right.in_whole_lots(Some(8_000)), right);
        // u64 accumulation safely saturates to u32::MAX without intermediate overflow.
        let huge = of(u32::MAX - 1, u32::MAX - 1, u32::MAX - 1);
        assert_eq!(huge.in_whole_lots(Some(8_000)), of(0, 0, u32::MAX));
    }

    #[test]
    fn test_add_all_and_known_per_thousand() {
        let mut t = FlowTotal::default();
        assert_eq!(t.known_per_thousand(), None, "nothing traded is not 0");
        t.add(FlowMinute {
            buyer: 65,
            seller: 130,
            not_known: 4_805,
        });
        assert_eq!((t.all(), t.known_per_thousand()), (5_000, Some(39)));
        let full = FlowTotal {
            buyer: u64::MAX,
            seller: 1,
            not_known: 1,
        };
        assert_eq!(full.all(), u64::MAX);
        assert_eq!(full.known_per_thousand(), Some(1_000));
    }
}
