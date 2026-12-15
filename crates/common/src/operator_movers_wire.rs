//! Bounded read-only movers transport shared by the app helper and operator Lambda.
//! The Lambda includes this dependency-light source directly to avoid linking common.
//! These are transport definitions, not a second price/F&O calculation engine.

use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_WIRE_BYTES: usize = 20_000;
pub const MAX_SOURCE_BYTES: usize = 256 * 1024;
pub const MAX_SOURCE_ROWS: usize = 1_000;
pub const SELECTION_LIMIT: usize = 20;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Stock {
    pub security_id: u64,
    pub segment: String,
    pub name: String,
    pub ltp: f64,
    pub prev_close: Option<f64>,
    /// The move requested by this view. The v1 protocol and default v2 Price
    /// Movers always compare LTP to the previous close. An explicit v2
    /// Extreme Openings category compares LTP to the session open.
    pub change: Option<f64>,
    pub change_pct: Option<f64>,
    pub volume: Option<u64>,
    pub value_cr: Option<f64>,
    pub last_trade_ist: String,
}

impl Stock {
    pub fn valid(&self) -> bool {
        self.segment == "NSE_EQ"
            && !self.name.is_empty()
            && self.name.len() <= 128
            && !self.name.chars().any(char::is_control)
            && self.last_trade_ist.len() <= 16
            && self.ltp.is_finite()
            && self.ltp > 0.0
            && [self.prev_close, self.change, self.change_pct, self.value_cr]
                .into_iter()
                .flatten()
                .all(f64::is_finite)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SourceStatus {
    Live,
    Stale,
    Closed,
    NoFnoList,
    NoIndexList,
    NoMtfList,
    NoData,
    Unreachable,
    QueryFailed,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Snapshot {
    pub status: SourceStatus,
    pub market_open: bool,
    pub as_of_ist: Option<String>,
    pub data_age_secs: Option<i64>,
    pub fno_stocks_total: usize,
    pub stocks_priced: usize,
    pub window_secs: i64,
    pub value_basis: String,
    pub selection_limit: usize,
    pub gainers_total: usize,
    pub losers_total: usize,
    pub gainers: Vec<Stock>,
    pub losers: Vec<Stock>,
}

impl Snapshot {
    /// Validate the complete envelope; malformed/truncated selections are never shown.
    pub fn valid(&self) -> bool {
        let counts_valid = self.selection_limit == SELECTION_LIMIT
            && self.stocks_priced <= MAX_SOURCE_ROWS
            && self.stocks_priced <= self.fno_stocks_total
            && self.fno_stocks_total <= 10_000
            && self.gainers_total <= self.stocks_priced
            && self.losers_total <= self.stocks_priced.saturating_sub(self.gainers_total)
            && self.gainers.len() == self.gainers_total.min(SELECTION_LIMIT)
            && self.losers.len() == self.losers_total.min(SELECTION_LIMIT);
        let rows_valid = self.gainers.iter().chain(&self.losers).all(Stock::valid)
            && ordered(&self.gainers, true)
            && ordered(&self.losers, false);
        let unique = {
            let mut ids = std::collections::HashSet::new();
            self.gainers
                .iter()
                .chain(&self.losers)
                .all(|s| ids.insert(s.security_id))
        };
        let timestamps_valid = self.as_of_ist.as_ref().is_none_or(|s| s.len() <= 16)
            && self.data_age_secs.is_none_or(|n| n >= 0)
            && (self.stocks_priced == 0
                || (self.as_of_ist.is_some() && self.data_age_secs.is_some()));
        let status_valid = match self.status {
            SourceStatus::Live => {
                self.market_open
                    && self.stocks_priced > 0
                    && self.data_age_secs.is_some_and(|n| (0..=60).contains(&n))
            }
            SourceStatus::Stale => self.market_open && self.stocks_priced > 0,
            // After the close the snapshot may carry the ended session's
            // final stored prices (owner 2026-11-03), so priced is allowed.
            SourceStatus::Closed => !self.market_open,
            _ => self.stocks_priced == 0,
        };
        counts_valid
            && rows_valid
            && unique
            && timestamps_valid
            && status_valid
            && self.window_secs > 0
            && self.window_secs <= 86_400
            && self.value_basis.len() <= 256
    }
}

fn ordered(rows: &[Stock], positive: bool) -> bool {
    rows.iter().all(|s| {
        s.change_pct
            .is_some_and(|p| if positive { p > 0.0 } else { p < 0.0 })
    }) && rows
        .windows(2)
        .all(|pair| match (pair[0].change_pct, pair[1].change_pct) {
            (Some(a), Some(b)) => {
                if positive {
                    a >= b
                } else {
                    a <= b
                }
            }
            _ => false,
        })
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BridgeError {
    InstanceStopped,
    InstanceUnavailable,
    BridgeUnavailable,
    CredentialsUnavailable,
    AppUnauthorized,
    AppUnavailable,
    Timeout,
    InvalidResponse,
    ResponseTooLarge,
    Busy,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Outcome {
    Snapshot { snapshot: Snapshot },
    Error { code: BridgeError },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Reply {
    pub version: u32,
    pub captured_at_epoch_secs: i64,
    #[serde(flatten)]
    pub outcome: Outcome,
}

impl Reply {
    pub fn error(code: BridgeError, now: i64) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            captured_at_epoch_secs: now,
            outcome: Outcome::Error { code },
        }
    }

    pub fn valid_at(&self, now: i64) -> bool {
        self.version == PROTOCOL_VERSION
            && self.captured_at_epoch_secs <= now.saturating_add(5)
            && self.captured_at_epoch_secs >= now.saturating_sub(60)
            && match &self.outcome {
                Outcome::Snapshot { snapshot } => snapshot.valid(),
                Outcome::Error { .. } => true,
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_stock(security_id: u64, name: &str, change_pct: Option<f64>) -> Stock {
        Stock {
            security_id,
            segment: "NSE_EQ".to_string(),
            name: name.to_string(),
            ltp: 100.0,
            prev_close: Some(98.0),
            change: change_pct,
            change_pct,
            volume: Some(1_000),
            value_cr: Some(12.5),
            last_trade_ist: "11:15:30".to_string(),
        }
    }

    fn closed_snapshot() -> Snapshot {
        Snapshot {
            status: SourceStatus::Closed,
            market_open: false,
            as_of_ist: Some("15:30:00".to_string()),
            data_age_secs: Some(0),
            fno_stocks_total: 10,
            stocks_priced: 3,
            window_secs: 900,
            value_basis: "Unavailable".to_string(),
            selection_limit: SELECTION_LIMIT,
            gainers_total: 1,
            losers_total: 1,
            gainers: vec![sample_stock(1, "INFY", Some(2.5))],
            losers: vec![sample_stock(2, "TCS", Some(-1.5))],
        }
    }

    #[test]
    fn test_wire_constants_pinned() {
        assert_eq!(MAX_SOURCE_BYTES, 262_144);
    }

    #[test]
    fn test_stock_valid_boundaries_and_isolated_field_invalidations() {
        let base = sample_stock(1, "INFY", Some(1.5));
        assert!(base.valid());

        // Exact max-length boundaries: name = 128 chars, last_trade_ist = 16 chars.
        let mut max_valid = base.clone();
        max_valid.name = "A".repeat(128);
        max_valid.last_trade_ist = "1".repeat(16);
        assert!(max_valid.valid());

        // Valid with all optional floats set to None.
        let mut none_optionals = base.clone();
        none_optionals.prev_close = None;
        none_optionals.change = None;
        none_optionals.change_pct = None;
        none_optionals.value_cr = None;
        assert!(none_optionals.valid());

        // Isolated single-field invalidations.
        let cases: &[(&str, fn(&mut Stock))] = &[
            ("wrong segment", |s| s.segment = "BSE_EQ".to_string()),
            ("empty name", |s| s.name.clear()),
            ("name 129 chars", |s| s.name = "A".repeat(129)),
            ("control char in name", |s| s.name = "INFY\n".to_string()),
            ("last_trade_ist 17 chars", |s| {
                s.last_trade_ist = "1".repeat(17)
            }),
            ("ltp infinity", |s| s.ltp = f64::INFINITY),
            ("ltp zero", |s| s.ltp = 0.0),
            ("ltp negative", |s| s.ltp = -1.0),
            ("prev_close NaN", |s| s.prev_close = Some(f64::NAN)),
            ("prev_close Inf", |s| s.prev_close = Some(f64::INFINITY)),
            ("change NaN", |s| s.change = Some(f64::NAN)),
            ("change Inf", |s| s.change = Some(f64::INFINITY)),
            ("change_pct NaN", |s| s.change_pct = Some(f64::NAN)),
            ("change_pct Inf", |s| s.change_pct = Some(f64::INFINITY)),
            ("value_cr NaN", |s| s.value_cr = Some(f64::NAN)),
            ("value_cr Inf", |s| s.value_cr = Some(f64::INFINITY)),
        ];
        for &(label, mutate) in cases {
            let mut bad = base.clone();
            mutate(&mut bad);
            assert!(!bad.valid(), "expected Stock::valid() == false for {label}");
        }
    }

    #[test]
    fn test_ordered_enforces_sign_and_monotonic_direction() {
        let rows = |pcts: &[Option<f64>]| -> Vec<Stock> {
            pcts.iter()
                .enumerate()
                .map(|(i, &p)| sample_stock((i + 1) as u64, "INFY", p))
                .collect()
        };

        assert!(ordered(&[], true));
        assert!(ordered(&[], false));

        // Gainers (positive = true): strictly positive, non-increasing.
        assert!(ordered(&rows(&[Some(2.0), Some(1.0)]), true));
        assert!(ordered(&rows(&[Some(1.0), Some(1.0)]), true));
        assert!(!ordered(&rows(&[Some(1.0), Some(2.0)]), true));
        assert!(!ordered(&rows(&[Some(0.0)]), true));
        assert!(!ordered(&rows(&[Some(-1.0)]), true));
        assert!(!ordered(&rows(&[None]), true));

        // Losers (positive = false): strictly negative, non-decreasing.
        assert!(ordered(&rows(&[Some(-2.0), Some(-1.0)]), false));
        assert!(ordered(&rows(&[Some(-1.0), Some(-1.0)]), false));
        assert!(!ordered(&rows(&[Some(-1.0), Some(-2.0)]), false));
        assert!(!ordered(&rows(&[Some(0.0)]), false));
        assert!(!ordered(&rows(&[Some(1.0)]), false));
        assert!(!ordered(&rows(&[None]), false));
    }

    #[test]
    fn test_snapshot_valid_statuses_boundaries_and_isolated_failures() {
        let base = closed_snapshot();
        assert!(base.valid());

        // Valid NoData (zero priced, absent timestamps).
        let no_data = Snapshot {
            status: SourceStatus::NoData,
            market_open: true,
            as_of_ist: None,
            data_age_secs: None,
            fno_stocks_total: 10,
            stocks_priced: 0,
            window_secs: 1,
            value_basis: String::new(),
            selection_limit: SELECTION_LIMIT,
            gainers_total: 0,
            losers_total: 0,
            gainers: vec![],
            losers: vec![],
        };
        assert!(no_data.valid());

        // Valid Live at exact upper data_age_secs boundary (60) and lower boundary (0).
        let mut live = base.clone();
        live.status = SourceStatus::Live;
        live.market_open = true;
        live.data_age_secs = Some(60);
        assert!(live.valid());
        live.data_age_secs = Some(0);
        assert!(live.valid());

        // Valid Stale with data_age_secs > 60.
        let mut stale = base.clone();
        stale.status = SourceStatus::Stale;
        stale.market_open = true;
        stale.data_age_secs = Some(120);
        assert!(stale.valid());

        // Exact inclusive upper boundaries that MUST remain valid:
        // stocks_priced == MAX_SOURCE_ROWS, stocks_priced == fno_stocks_total,
        // fno_stocks_total == 10_000, gainers_total == stocks_priced,
        // losers_total == stocks_priced - gainers_total, as_of_ist = 16 chars,
        // window_secs = 86_400, value_basis = 256 chars.
        let mut max_counts = base.clone();
        max_counts.fno_stocks_total = 10_000;
        max_counts.stocks_priced = MAX_SOURCE_ROWS;
        max_counts.gainers_total = 0;
        max_counts.losers_total = 0;
        max_counts.gainers.clear();
        max_counts.losers.clear();
        max_counts.as_of_ist = Some("1".repeat(16));
        max_counts.window_secs = 86_400;
        max_counts.value_basis = "v".repeat(256);
        assert!(max_counts.valid());

        let mut priced_eq_fno = max_counts.clone();
        priced_eq_fno.fno_stocks_total = MAX_SOURCE_ROWS;
        assert!(priced_eq_fno.valid());

        let mut exact_totals = base.clone();
        exact_totals.stocks_priced = 2;
        exact_totals.gainers_total = 1;
        exact_totals.losers_total = 1;
        assert!(exact_totals.valid());

        let mut all_gainers = base.clone();
        all_gainers.stocks_priced = 1;
        all_gainers.gainers_total = 1;
        all_gainers.losers_total = 0;
        all_gainers.losers.clear();
        assert!(all_gainers.valid());

        // Capped lists: gainers_total / losers_total > SELECTION_LIMIT while vec len == SELECTION_LIMIT.
        let mut capped = base.clone();
        capped.fno_stocks_total = 100;
        capped.stocks_priced = 50;
        capped.gainers_total = SELECTION_LIMIT + 1;
        capped.losers_total = SELECTION_LIMIT + 1;
        capped.gainers = (0..SELECTION_LIMIT)
            .map(|i| sample_stock((i + 1) as u64, "G", Some((SELECTION_LIMIT - i) as f64)))
            .collect();
        capped.losers = (0..SELECTION_LIMIT)
            .map(|i| sample_stock((100 + i) as u64, "L", Some(-((SELECTION_LIMIT - i) as f64))))
            .collect();
        assert!(capped.valid());

        // Isolated single-field failure cases against valid Closed base.
        let closed_failures: &[(&str, fn(&mut Snapshot))] = &[
            ("selection_limit mismatch", |s| {
                s.selection_limit = SELECTION_LIMIT - 1
            }),
            ("stocks_priced > MAX_SOURCE_ROWS", |s| {
                s.fno_stocks_total = MAX_SOURCE_ROWS + 1;
                s.stocks_priced = MAX_SOURCE_ROWS + 1;
            }),
            ("stocks_priced > fno_stocks_total", |s| {
                s.fno_stocks_total = 2;
                s.stocks_priced = 3;
            }),
            ("fno_stocks_total > 10_000", |s| {
                s.fno_stocks_total = 10_001;
            }),
            ("gainers_total > stocks_priced", |s| {
                s.stocks_priced = 1;
                s.gainers_total = 2;
                s.losers_total = 0;
                s.gainers = vec![
                    sample_stock(1, "A", Some(2.0)),
                    sample_stock(3, "B", Some(1.0)),
                ];
                s.losers.clear();
            }),
            ("losers_total > stocks_priced - gainers_total", |s| {
                s.stocks_priced = 2;
                s.gainers_total = 1;
                s.losers_total = 2;
                s.losers = vec![
                    sample_stock(2, "C", Some(-2.0)),
                    sample_stock(4, "D", Some(-1.0)),
                ];
            }),
            ("gainers_total != gainers.len()", |s| {
                s.gainers_total = 2;
            }),
            ("losers_total != losers.len()", |s| {
                s.losers_total = 2;
            }),
            ("misordered gainers", |s| {
                s.gainers_total = 2;
                s.gainers = vec![
                    sample_stock(1, "A", Some(1.0)),
                    sample_stock(3, "B", Some(2.0)),
                ];
            }),
            ("misordered losers", |s| {
                s.losers_total = 2;
                s.losers = vec![
                    sample_stock(2, "C", Some(-1.0)),
                    sample_stock(4, "D", Some(-2.0)),
                ];
            }),
            ("invalid stock in gainers", |s| {
                s.gainers[0].ltp = 0.0;
            }),
            ("invalid stock in losers", |s| {
                s.losers[0].segment = "BSE_EQ".to_string();
            }),
            ("duplicate security_id across gainers and losers", |s| {
                s.losers[0].security_id = s.gainers[0].security_id;
            }),
            ("as_of_ist 17 chars", |s| {
                s.as_of_ist = Some("1".repeat(17));
            }),
            ("data_age_secs = Some(-1)", |s| {
                s.data_age_secs = Some(-1);
            }),
            ("stocks_priced > 0 with None/None timestamps", |s| {
                s.as_of_ist = None;
                s.data_age_secs = None;
            }),
            ("stocks_priced > 0 with Some/None timestamps", |s| {
                s.data_age_secs = None;
            }),
            ("stocks_priced > 0 with None/Some timestamps", |s| {
                s.as_of_ist = None;
            }),
            ("Closed with market_open = true", |s| {
                s.market_open = true;
            }),
            ("window_secs = 0", |s| {
                s.window_secs = 0;
            }),
            ("window_secs = -1", |s| {
                s.window_secs = -1;
            }),
            ("window_secs = 86_401", |s| {
                s.window_secs = 86_401;
            }),
            ("value_basis 257 chars", |s| {
                s.value_basis = "v".repeat(257);
            }),
        ];
        for &(label, mutate) in closed_failures {
            let mut bad = base.clone();
            mutate(&mut bad);
            assert!(
                !bad.valid(),
                "expected Snapshot::valid() == false for {label}"
            );
        }

        // Status-specific isolated failures: Live, Stale, and fallback (`NoData`).
        let mut live_closed_market = live.clone();
        live_closed_market.market_open = false;
        assert!(!live_closed_market.valid());

        let mut live_zero_priced = no_data.clone();
        live_zero_priced.status = SourceStatus::Live;
        live_zero_priced.as_of_ist = Some("11:15:30".to_string());
        live_zero_priced.data_age_secs = Some(5);
        assert!(!live_zero_priced.valid());

        let mut live_too_old = live.clone();
        live_too_old.data_age_secs = Some(61);
        assert!(!live_too_old.valid());

        let mut stale_closed_market = stale.clone();
        stale_closed_market.market_open = false;
        assert!(!stale_closed_market.valid());

        let mut stale_zero_priced = no_data.clone();
        stale_zero_priced.status = SourceStatus::Stale;
        assert!(!stale_zero_priced.valid());

        let mut no_data_with_priced = base.clone();
        no_data_with_priced.status = SourceStatus::NoData;
        no_data_with_priced.stocks_priced = 1;
        no_data_with_priced.gainers_total = 1;
        no_data_with_priced.losers_total = 0;
        no_data_with_priced.losers.clear();
        assert!(!no_data_with_priced.valid());
    }

    #[test]
    fn test_valid_at_requires_known_protocol_and_bounded_capture_clock() {
        let now = 1_800_000_000;
        for (age, expected) in [(-6, false), (-5, true), (0, true), (60, true), (61, false)] {
            let reply = Reply::error(BridgeError::AppUnavailable, now - age);
            assert_eq!(reply.valid_at(now), expected, "capture age {age}");
        }
        for invalid in [i64::MIN, i64::MAX] {
            assert!(!Reply::error(BridgeError::Timeout, invalid).valid_at(now));
        }
        for version in [0, 2, u32::MAX] {
            let mut reply = Reply::error(BridgeError::Timeout, now);
            reply.version = version;
            assert!(!reply.valid_at(now));
        }
        // Snapshot outcome delegates to Snapshot::valid().
        let valid_reply = Reply {
            version: PROTOCOL_VERSION,
            captured_at_epoch_secs: now,
            outcome: Outcome::Snapshot {
                snapshot: closed_snapshot(),
            },
        };
        assert!(valid_reply.valid_at(now));
        let mut bad_snap = closed_snapshot();
        bad_snap.window_secs = 0;
        let invalid_reply = Reply {
            version: PROTOCOL_VERSION,
            captured_at_epoch_secs: now,
            outcome: Outcome::Snapshot { snapshot: bad_snap },
        };
        assert!(!invalid_reply.valid_at(now));
    }
}
