//! `[live_fill] session_bells`: whether this build may trade a recipe on its
//! own session (candles from 09:15:00, the candle-end and clock bells, the
//! square-off), and what the order runtime needs to finish a square-off the
//! chain could not.
//!
//! Default OFF. The start is refused, never guessed:
//!
//! * switch off, recipe with a `session` block: the strategy was tested on
//!   candles and bells it would not get;
//! * switch off, a candle size the midnight grid cuts at other minutes than
//!   brutex does (2, 4, 10, 30, 60 minutes);
//! * switch on, recipe without the block: tickvault has no square-off time of
//!   its own;
//! * switch on, a Muhurat date, or no calendar to ask: the recipe's times are
//!   an ordinary day's;
//! * the exit watch is on too and squares off before the recipe does.
//!
//! Cold: once per chain start.

use std::collections::HashMap;

use tickvault_common::config::LiveFillExitWatchConfig;
use tickvault_trading::brutex_host::InstrumentKey;
use tickvault_trading::brutex_host::session_grid::grids_agree;

use super::chain::{ChainSetup, ContractSpec};
use super::paper_rows::sod_text;

/// Spare seconds between the end of the chain's own first square-off window
/// and the order runtime closing what is left.
const BACKSTOP_MARGIN_SECS: i64 = 60;
const SECS_PER_DAY: i64 = 86_400;

/// What the order runtime needs to close a strategy's leftover paper positions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SquareOffPlan {
    /// IST epoch day the plan is for; on any other day it does nothing.
    pub trading_day: i64,
    /// The recipe's square-off, seconds of day.
    pub square_off_sod: i64,
    /// From here the runtime closes what is still open, seconds of day.
    pub backstop_sod: i64,
    pub recipe: String,
    pub recipe_version: u32,
    /// The strategy's own instruments: nothing else is closed.
    pub contracts: HashMap<InstrumentKey, ContractSpec>,
}

/// Whether the chain may start with `setup`, and the runtime's square-off plan
/// when the bells are on. `muhurat` is the calendar's answer for the trading
/// day (`None`: no calendar).
///
/// # Errors
/// Why not, as text (see the module docs).
pub fn session_gate(
    enabled: bool,
    setup: &ChainSetup,
    muhurat: Option<bool>,
    fill_window_secs: i64,
) -> Result<Option<SquareOffPlan>, String> {
    let Some(rules) = setup.recipe.session.as_ref() else {
        if enabled {
            return Err(
                "[live_fill] session_bells is on but the recipe has no session block, so its \
                 square-off time is not known"
                    .to_owned(),
            );
        }
        return match setup.engine_frames_secs.iter().find(|&&f| !grids_agree(f)) {
            Some(f) => Err(format!(
                "a {f} s candle cut from midnight is not the 09:15:00 candle the strategy was \
                 tested on; the recipe needs a session block and [live_fill] session_bells"
            )),
            None => Ok(None),
        };
    };
    if !enabled {
        return Err(
            "the recipe was tested with session candles, bells and a square-off, and [live_fill] \
             session_bells is off"
                .to_owned(),
        );
    }
    match muhurat {
        Some(false) => {}
        Some(true) => {
            return Err(
                "a Muhurat day: the recipe's session times are an ordinary day's".to_owned(),
            );
        }
        None => return Err("no trading calendar to tell a Muhurat day by".to_owned()),
    }
    let plan = rules.plan().map_err(|e| e.to_string())?;
    Ok(Some(SquareOffPlan {
        trading_day: setup.trading_day,
        square_off_sod: plan.square_off_sod,
        backstop_sod: plan
            .square_off_sod
            .saturating_add(fill_window_secs)
            .saturating_add(BACKSTOP_MARGIN_SECS),
        recipe: setup.recipe.name.clone(),
        recipe_version: setup.recipe.version,
        contracts: setup.contracts.clone(),
    }))
}

/// Whether the exit watch lets the recipe trade to its own square-off. Its
/// square-off time is the config's: an earlier one would close every trade,
/// and refuse every entry, before the recipe asks for it.
///
/// # Errors
/// The two times, as text.
pub fn watch_fits_session(
    plan: Option<&SquareOffPlan>,
    watch: &LiveFillExitWatchConfig,
) -> Result<(), String> {
    let watch_sod = i64::from(watch.square_off_secs_of_day_ist);
    match plan {
        Some(p) if watch.enabled && watch_sod < p.square_off_sod => Err(format!(
            "[live_fill.exit_watch] squares off at {}, before the recipe's own {}; set \
             square_off_secs_of_day_ist to {} or later",
            sod_text(watch_sod),
            sod_text(p.square_off_sod),
            p.square_off_sod
        )),
        _ => Ok(()),
    }
}

/// The IST date of an IST epoch day, `None` when out of range. O(1).
#[must_use]
pub fn date_of_day(trading_day: i64) -> Option<chrono::NaiveDate> {
    chrono::DateTime::from_timestamp(trading_day.checked_mul(SECS_PER_DAY)?, 0)
        .map(|t| t.date_naive())
}

#[cfg(test)]
#[path = "session_bells_tests.rs"]
mod tests;
