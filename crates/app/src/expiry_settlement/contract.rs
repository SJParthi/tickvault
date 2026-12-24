//! What a leftover position is, from the contract file of the day it was held
//! (`dhan_contract_universe::read_contract_artifact`, already on disk; nothing
//! is downloaded). One pass over the file, O(rows), only while a leftover has
//! no contract yet.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use tickvault_common::expiry_settlement_config::{ExpirySettlementConfig, parse_day_ymd};
use tickvault_common::types::ExchangeSegment;

use super::store::LeftoverState;
use crate::dhan_contract_universe::ContractRow;
use crate::expiry_scope_check::artifact_option_segment;

/// The kind of contract, for what happens on its last day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ContractKind {
    IndexCall,
    IndexPut,
    StockOption,
    Future,
}

/// The contract behind a leftover position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LeftoverContract {
    pub(crate) underlying: String,
    pub(crate) kind: ContractKind,
    /// `YYYYMMDD`.
    pub(crate) expiry_ymd: u32,
    /// 0 for a future.
    pub(crate) strike_paise: i64,
}

impl LeftoverContract {
    /// `NIFTY-29Dec2026-26000-CE`; the expiry stays a number if it is no date.
    pub(crate) fn label(&self) -> String {
        let expiry = NaiveDate::parse_from_str(&self.expiry_ymd.to_string(), "%Y%m%d").map_or_else(
            |_| self.expiry_ymd.to_string(),
            |d| d.format("%d%b%Y").to_string(),
        );
        let (whole, part) = (self.strike_paise / 100, self.strike_paise % 100);
        let strike = if part == 0 {
            whole.to_string()
        } else {
            format!("{whole}.{part:02}")
        };
        let tail = match self.kind {
            ContractKind::IndexCall => "-CE",
            ContractKind::IndexPut => "-PE",
            ContractKind::StockOption => "-OPT",
            ContractKind::Future => return format!("{}-{expiry}-FUT", self.underlying),
        };
        format!("{}-{expiry}-{strike}{tail}", self.underlying)
    }
}

fn contract_of(row: &ContractRow) -> Result<LeftoverContract, &'static str> {
    let incomplete = Err("contract_row_incomplete");
    if row.e == 0 || row.u.trim().is_empty() {
        return incomplete;
    }
    let kind = match (row.c.as_str(), row.l.as_str()) {
        ("OPTIDX", "CE") => ContractKind::IndexCall,
        ("OPTIDX", "PE") => ContractKind::IndexPut,
        ("OPTSTK", _) => ContractKind::StockOption,
        ("FUTIDX" | "FUTSTK", _) => ContractKind::Future,
        _ => return incomplete,
    };
    if matches!(kind, ContractKind::IndexCall | ContractKind::IndexPut) && row.s <= 0 {
        return incomplete;
    }
    Ok(LeftoverContract {
        underlying: row.u.trim().to_owned(),
        kind,
        expiry_ymd: row.e,
        strike_paise: row.s.max(0),
    })
}

/// The one contract `(security_id, segment)` names in the file of `day`. A row
/// that expired before `day` is passed over: Dhan reuses ids, and what was
/// held that day cannot be a contract that was already gone.
///
/// # Errors
/// It is not listed, listed as two different contracts, or incomplete.
pub(crate) fn find_contract(
    rows: &[ContractRow],
    security_id: u64,
    segment: ExchangeSegment,
    day: NaiveDate,
) -> Result<LeftoverContract, &'static str> {
    let day_ymd = parse_day_ymd(&day.to_string()).ok_or("day_unusable")?;
    let gone = |r: &ContractRow| r.e != 0 && r.e < day_ymd;
    let mut found: Option<LeftoverContract> = None;
    for row in rows.iter().filter(|r| {
        r.i == security_id && artifact_option_segment(&r.x) == Some(segment) && !gone(r)
    }) {
        let this = contract_of(row)?;
        if found.as_ref().is_some_and(|f| *f != this) {
            return Err("contract_id_ambiguous");
        }
        found = Some(this);
    }
    found.ok_or("contract_not_in_the_day_file")
}

/// What to do with a leftover of `contract` held on `day`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NextStep {
    /// Record this and stop (or wait, for an `Awaiting`).
    Record(LeftoverState),
    /// An expired index option with its final price known: read what the
    /// option traded at, then work out the result.
    WorkOut { call: bool, final_price: i64 },
}

/// The rule for each kind of contract. A stock option is settled in shares,
/// not money, so it is refused by name, as brutex does. A future is settled at
/// the same final price but is not subscribed or traded here.
pub(crate) fn next_step(
    contract: &LeftoverContract,
    day: NaiveDate,
    cfg: &ExpirySettlementConfig,
) -> NextStep {
    let refused = |why: &str| {
        NextStep::Record(LeftoverState::Refused {
            why: why.to_owned(),
        })
    };
    if parse_day_ymd(&day.to_string()).is_none_or(|held| contract.expiry_ymd > held) {
        return NextStep::Record(LeftoverState::RunsOn);
    }
    let call = match contract.kind {
        ContractKind::IndexCall => true,
        ContractKind::IndexPut => false,
        ContractKind::StockOption => return refused("stock_option_settles_in_shares"),
        ContractKind::Future => return refused("future_not_settled_here"),
    };
    match cfg.final_price(&contract.underlying, contract.expiry_ymd) {
        Ok(final_price) => NextStep::WorkOut { call, final_price },
        Err(why) => NextStep::Record(LeftoverState::Awaiting {
            why: why.to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::expiry_settlement_config::FinalPriceRow;

    fn row(i: u64, class: &str, leg: &str, expiry: u32) -> ContractRow {
        ContractRow {
            i,
            x: "NSE".to_owned(),
            c: class.to_owned(),
            e: expiry,
            s: 2_600_000,
            l: leg.to_owned(),
            u: "NIFTY".to_owned(),
            z: 75,
        }
    }

    const FNO: ExchangeSegment = ExchangeSegment::NseFno;

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 29).expect("date")
    }

    /// Dhan reuses ids: the expired twin is not what was held, on either side
    /// of the current row.
    #[test]
    fn test_find_contract_passes_over_an_expired_twin() {
        let gone = row(1, "OPTSTK", "PE", 20_261_124);
        let now = row(1, "OPTIDX", "CE", 20_261_229);
        for rows in [[gone.clone(), now.clone()], [now, gone.clone()]] {
            let found = find_contract(&rows, 1, FNO, day()).expect("the current one");
            assert_eq!(found.label(), "NIFTY-29Dec2026-26000-CE");
        }
        assert_eq!(
            find_contract(&[gone], 1, FNO, day()),
            Err("contract_not_in_the_day_file")
        );
    }

    #[test]
    fn test_find_contract_needs_exactly_one_complete_contract() {
        let call = row(1, "OPTIDX", "CE", 20_261_229);
        let bse = ContractRow {
            x: "BSE".to_owned(),
            u: "SENSEX".to_owned(),
            ..call.clone()
        };
        let rows = [
            call.clone(),
            bse,
            call.clone(),
            row(2, "OPTIDX", "", 20_261_229),
        ];
        let found = find_contract(&rows, 1, FNO, day()).expect("one contract, listed twice");
        assert_eq!(found.kind, ContractKind::IndexCall);
        assert_eq!(found.label(), "NIFTY-29Dec2026-26000-CE");
        let other = find_contract(&rows, 1, ExchangeSegment::BseFno, day()).expect("the BSE one");
        assert_eq!(other.underlying, "SENSEX");
        assert_eq!(
            find_contract(&rows, 2, FNO, day()),
            Err("contract_row_incomplete")
        );
        assert_eq!(
            find_contract(&rows, 3, FNO, day()),
            Err("contract_not_in_the_day_file")
        );
        let two = [call, row(1, "OPTIDX", "PE", 20_261_229)];
        assert_eq!(
            find_contract(&two, 1, FNO, day()),
            Err("contract_id_ambiguous")
        );
        let no_strike = ContractRow {
            s: 0,
            ..row(1, "OPTIDX", "PE", 20_261_229)
        };
        assert_eq!(
            find_contract(&[no_strike], 1, FNO, day()),
            Err("contract_row_incomplete")
        );
    }

    #[test]
    fn test_next_step_for_every_kind_of_contract() {
        let day = day();
        let mut cfg = ExpirySettlementConfig::default();
        let step = |rows: ContractRow, cfg: &ExpirySettlementConfig| {
            next_step(
                &find_contract(&[rows], 1, FNO, day).expect("contract"),
                day,
                cfg,
            )
        };
        let state = NextStep::Record;
        // Next week's option did not expire today.
        assert_eq!(
            step(row(1, "OPTIDX", "CE", 20_270_105), &cfg),
            state(LeftoverState::RunsOn)
        );
        assert_eq!(
            step(row(1, "OPTIDX", "CE", 20_261_229), &cfg),
            state(LeftoverState::Awaiting {
                why: "final_price_missing".to_owned()
            })
        );
        assert_eq!(
            step(row(1, "OPTSTK", "CE", 20_261_229), &cfg),
            state(LeftoverState::Refused {
                why: "stock_option_settles_in_shares".to_owned()
            })
        );
        assert_eq!(
            step(row(1, "FUTIDX", "", 20_261_229), &cfg),
            state(LeftoverState::Refused {
                why: "future_not_settled_here".to_owned()
            })
        );
        cfg.final_prices.push(FinalPriceRow {
            index: "NIFTY".to_owned(),
            expiry: "2026-12-29".to_owned(),
            price_paise: 2_613_625,
            source: "https://nsearchives.nseindia.com/x".to_owned(),
        });
        assert_eq!(
            step(row(1, "OPTIDX", "PE", 20_261_229), &cfg),
            NextStep::WorkOut {
                call: false,
                final_price: 2_613_625
            }
        );
    }

    #[test]
    fn test_label_keeps_a_half_rupee_strike_and_a_future() {
        let mut c = LeftoverContract {
            underlying: "ITC".to_owned(),
            kind: ContractKind::StockOption,
            expiry_ymd: 20_261_229,
            strike_paise: 41_250,
        };
        assert_eq!(c.label(), "ITC-29Dec2026-412.50-OPT");
        c.kind = ContractKind::Future;
        c.expiry_ymd = 7;
        assert_eq!(c.label(), "ITC-7-FUT");
    }
}
