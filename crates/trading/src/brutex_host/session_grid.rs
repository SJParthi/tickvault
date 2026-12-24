//! The session a recipe was tested on: where its candles start, how its last
//! candle ends, and its two clock times (last own order, square-off).
//!
//! brutex cuts every candle size from the 09:15:00 session open, not from
//! midnight (`common_feat` `Fold`: candle `k` covers
//! `[open + k·size, open + (k+1)·size)`, the last one cut at the session end;
//! `spikefade` `screen::window` drops that short last one instead). A 60
//! minute candle is therefore 09:15-10:15, never 09:00-10:00. The times come
//! from the recipe's `session` block and nowhere else: tickvault holds no
//! default for a strategy's square-off time, so a recipe without the block
//! gets none of this and `[live_fill] session_bells` refuses it.
//!
//! # Complexity
//!
//! [`SessionRules::plan`] and [`CandleEndSchedule::new`]: cold.
//! [`CandleEndSchedule::next_end`]: O(1), one load.
//! [`CandleEndSchedule::pop`]: O(candle sizes), at most 255, once per candle
//! end; no allocation. [`CandleEndSchedule::peek`]: the same, on each pass
//! while an end is due but its candles have not all left.

// O(1) EXEMPT: begin — cold path: the recipe's block is checked once at load and the schedule built once a day. What repeats allocates nothing: `next_end` (one load) runs on every pass of the paper chain, `candle_at` (fixed arithmetic) per late print, `peek` and `pop` (O(candle sizes)) only while a candle end is due.
use super::Refusal;

const SECS_PER_DAY: i64 = 86_400;
/// 09:15:00 IST, seconds of day: the only session open a recipe may name (the
/// stored candles start there too, `MARKET_OPEN_SECS_OF_DAY`).
pub const RECIPE_SESSION_OPEN_SOD: i64 = super::live_candles::MARKET_OPEN_SECS_OF_DAY;
/// 15:30:00 IST, seconds of day: the only strategy session close a recipe may
/// name (brutex `cal::CLOSE_S`, tickvault `live_fill::timing`).
pub const RECIPE_SESSION_CLOSE_SOD: i64 = 55_800;
/// Basis points in a whole.
const FULL_COVERAGE_BPS: u16 = 10_000;

/// What to do with a day's last candle when the size does not divide the
/// session (a 60 minute candle from 15:15 has only 15 minutes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LastCandle {
    /// Hand it over, ending at the session close (`common_feat`).
    KeepShort,
    /// Never hand it over (`spikefade`).
    Drop,
}

/// The recipe's `session` block, as published.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRules {
    /// `HH:MM:SS` IST: where every candle size starts counting.
    pub open: String,
    /// `HH:MM:SS` IST: no candle ends after it.
    pub close: String,
    /// `HH:MM:SS` IST: from here the strategy opens nothing new.
    pub last_own_order: String,
    /// `HH:MM:SS` IST: every position is closed from here.
    pub square_off: String,
    pub last_candle: LastCandle,
    /// The smallest share of the instrument list that must be trustworthy at a
    /// candle end for an entry ranked over the list, basis points.
    pub min_coverage_bps: u16,
}

/// The checked block, in seconds of the IST day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionPlan {
    pub span: SessionSpan,
    pub last_own_order_sod: i64,
    pub square_off_sod: i64,
    pub last_candle: LastCandle,
    pub min_coverage_bps: u16,
}

/// A trading session `[open, close)` in seconds of the IST day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionSpan {
    open_sod: i64,
    close_sod: i64,
}

impl SessionSpan {
    /// The whole IST day: candles cut from midnight.
    pub const WHOLE_DAY: Self = Self {
        open_sod: 0,
        close_sod: SECS_PER_DAY,
    };

    /// `None` unless `0 <= open < close <= 86,400`. O(1).
    #[must_use]
    pub const fn new(open_sod: i64, close_sod: i64) -> Option<Self> {
        if open_sod < 0 || open_sod >= close_sod || close_sod > SECS_PER_DAY {
            return None;
        }
        Some(Self {
            open_sod,
            close_sod,
        })
    }

    #[must_use]
    pub const fn open_sod(self) -> i64 {
        self.open_sod
    }

    #[must_use]
    pub const fn close_sod(self) -> i64 {
        self.close_sod
    }

    /// Session length, seconds.
    #[must_use]
    pub const fn len_secs(self) -> i64 {
        self.close_sod - self.open_sod
    }

    /// `(start, end)` IST epoch seconds of the `size`-second candle holding
    /// `secs`, counted from the open and cut at the close; `None` outside the
    /// session or for a size of 0. O(1).
    #[must_use]
    pub const fn candle_at(self, secs: i64, size: u32) -> Option<(i64, i64)> {
        let sod = secs.rem_euclid(SECS_PER_DAY);
        if size == 0 || sod < self.open_sod || sod >= self.close_sod {
            return None;
        }
        let midnight = secs - sod;
        let size = size as i64;
        let start = self.open_sod + (sod - self.open_sod) / size * size;
        let end = if start + size < self.close_sod {
            start + size
        } else {
            self.close_sod
        };
        Some((midnight + start, midnight + end))
    }
}

/// Whether the midnight grid the candle book used before gives a `size`
/// exactly the candles of the session grid: a candle starts at 09:15:00 and
/// one ends at 15:30:00. True for 1, 3, 5 and 15 minutes; false for 2, 4, 10,
/// 30 and 60. O(1).
#[must_use]
pub const fn grids_agree(size: u32) -> bool {
    if size == 0 {
        return false;
    }
    let size = size as i64;
    RECIPE_SESSION_OPEN_SOD % size == 0 && RECIPE_SESSION_CLOSE_SOD % size == 0
}

/// `HH:MM:SS` to seconds of day.
fn sod(field: &str, text: &str) -> Result<i64, Refusal> {
    chrono::NaiveTime::parse_from_str(text, "%H:%M:%S")
        .map(|t| i64::from(chrono::Timelike::num_seconds_from_midnight(&t)))
        .map_err(|_| Refusal::BadRecipe(format!("session.{field} {text:?} is not HH:MM:SS")))
}

impl SessionRules {
    /// Checks the block. Cold.
    ///
    /// # Errors
    /// A time that does not parse, an open or close other than 09:15:00 and
    /// 15:30:00 (tickvault feeds a strategy nothing outside them), clock times
    /// out of order, or a coverage outside 1..=10,000 basis points.
    pub fn plan(&self) -> Result<SessionPlan, Refusal> {
        let bad = |m: String| Err(Refusal::BadRecipe(m));
        let (open, close) = (sod("open", &self.open)?, sod("close", &self.close)?);
        if open != RECIPE_SESSION_OPEN_SOD || close != RECIPE_SESSION_CLOSE_SOD {
            return bad(format!(
                "session {}-{} is not 09:15:00-15:30:00, the only session tickvault feeds a \
                 strategy",
                self.open, self.close
            ));
        }
        let last = sod("last_own_order", &self.last_own_order)?;
        let square = sod("square_off", &self.square_off)?;
        if last <= open || last > square || square >= close {
            return bad(format!(
                "session times must be open < last_own_order ({}) <= square_off ({}) < close",
                self.last_own_order, self.square_off
            ));
        }
        if self.min_coverage_bps == 0 || self.min_coverage_bps > FULL_COVERAGE_BPS {
            return bad(format!(
                "session.min_coverage_bps {} must be in 1..={FULL_COVERAGE_BPS}",
                self.min_coverage_bps
            ));
        }
        let Some(span) = SessionSpan::new(open, close) else {
            return bad("session open is not before its close".to_owned());
        };
        Ok(SessionPlan {
            span,
            last_own_order_sod: last,
            square_off_sod: square,
            last_candle: self.last_candle,
            min_coverage_bps: self.min_coverage_bps,
        })
    }
}

/// Seconds of a recipe timeframe label: `<n>s`, `<n>m` or `<n>h`, `n` above 0
/// and the candle no longer than a day. `None` for anything else. O(len).
#[must_use]
pub fn timeframe_secs(label: &str) -> Option<u32> {
    let unit = label.chars().last()?;
    let mult = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3_600,
        _ => return None,
    };
    let digits = &label[..label.len() - unit.len_utf8()];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let secs = digits.parse::<u32>().ok()?.checked_mul(mult)?;
    (secs > 0 && i64::from(secs) <= SECS_PER_DAY).then_some(secs)
}

/// One candle end that is due: `(timeframe index, start, end)`, IST epoch
/// seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DueEnd {
    pub timeframe: u8,
    pub start_ist_secs: i64,
    pub end_ist_secs: i64,
}

/// Every candle end of ONE trading day, in `(end, timeframe)` order, whether
/// or not anything traded. Used by the live chain and by the approval replay,
/// so both ring the same bells.
#[derive(Debug, Clone)]
pub struct CandleEndSchedule {
    plan: SessionPlan,
    /// IST midnight of the day, epoch seconds.
    midnight: i64,
    sizes: Vec<u32>,
    /// The next candle of each size, `None` once the day has no more.
    next: Vec<Option<(i64, i64)>>,
    /// The earliest end pending, `i64::MAX` for none.
    next_end: i64,
}

impl CandleEndSchedule {
    /// The ends of `day` (IST epoch days) strictly after `after_secs`. Cold;
    /// the only allocation.
    ///
    /// # Errors
    /// No size, more than 255, a size of 0, or one longer than the session (it
    /// would have a single short candle, which no backtest ranks on).
    pub fn new(
        plan: SessionPlan,
        sizes: &[u32],
        day: i64,
        after_secs: i64,
    ) -> Result<Self, Refusal> {
        if sizes.is_empty() || sizes.len() > usize::from(u8::MAX) {
            return Err(Refusal::BadRecipe(format!(
                "{} candle sizes, want 1 to 255",
                sizes.len()
            )));
        }
        if let Some(s) = sizes
            .iter()
            .find(|&&s| s == 0 || i64::from(s) > plan.span.len_secs())
        {
            return Err(Refusal::BadRecipe(format!(
                "a {s} s candle does not fit the session"
            )));
        }
        let midnight = day.saturating_mul(SECS_PER_DAY);
        let mut s = Self {
            plan,
            midnight,
            sizes: sizes.to_vec(),
            next: vec![None; sizes.len()],
            next_end: i64::MAX,
        };
        let open = midnight.saturating_add(plan.span.open_sod());
        for i in 0..s.sizes.len() {
            // The candle holding `after_secs` ends after it; before the open,
            // the day's first candle.
            s.next[i] = s.candle_from(after_secs.max(open), s.sizes[i]);
        }
        s.refresh();
        Ok(s)
    }

    /// The candle of `size` holding `secs`, if it is on this day and the last
    /// candle rule keeps it. O(1).
    fn candle_from(&self, secs: i64, size: u32) -> Option<(i64, i64)> {
        if secs.div_euclid(SECS_PER_DAY).saturating_mul(SECS_PER_DAY) != self.midnight {
            return None;
        }
        let (a, e) = self.plan.span.candle_at(secs, size)?;
        if self.plan.last_candle == LastCandle::Drop && e - a < i64::from(size) {
            return None;
        }
        Some((a, e))
    }

    fn refresh(&mut self) {
        self.next_end = self
            .next
            .iter()
            .flatten()
            .map(|&(_, e)| e)
            .min()
            .unwrap_or(i64::MAX);
    }

    /// The earliest candle end not yet rung, `i64::MAX` when the day has none
    /// left. O(1).
    #[must_use]
    pub const fn next_end(&self) -> i64 {
        self.next_end
    }

    /// The start and end of the candle [`Self::pop`] would return. O(sizes).
    #[must_use]
    pub fn peek(&self) -> Option<DueEnd> {
        self.next.iter().enumerate().find_map(|(i, n)| {
            n.filter(|&(_, e)| e == self.next_end).map(|(a, e)| DueEnd {
                timeframe: u8::try_from(i).unwrap_or(u8::MAX),
                start_ist_secs: a,
                end_ist_secs: e,
            })
        })
    }

    /// Takes the earliest candle end (the lowest timeframe first when several
    /// end together) and moves that size on. O(sizes), no allocation.
    pub fn pop(&mut self) -> Option<DueEnd> {
        let due = self.peek()?;
        let i = usize::from(due.timeframe);
        self.next[i] = self.candle_from(due.end_ist_secs, self.sizes[i]);
        self.refresh();
        Some(due)
    }
}

// O(1) EXEMPT: end
#[cfg(test)]
#[path = "session_grid_tests.rs"]
mod tests;
