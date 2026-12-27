//! What `[special_sessions]` allows the paper chain to do today.
//!
//! The rule itself is [`tickvault_common::special_days::EntryGate`]. This file
//! only hands it the config read at boot and the installed calendar. The gate
//! is worked out when the chain is built and at each day change, so an entry
//! reads one stored value and an exit reads nothing.
//!
//! Off (`order_rules_enabled = false`, the default), or in a process that
//! never booted the chain (the offline replay, unit tests), every entry
//! passes, as before.
//!
//! It also moves the exit watch's two clock times on a special day
//! ([`exit_times_for`], owner, 2026-12-25), whatever that switch says.

use std::sync::OnceLock;

use tickvault_common::config::LiveFillExitWatchConfig;
use tickvault_common::market_hours::{installed_order_day, own_session_on_ist_day};
use tickvault_common::special_days::{EntryGate, OrderDay, SpecialSessionsConfig};

/// The rules of this process, set once by `live_fill::boot`.
static RULES: OnceLock<SpecialSessionsConfig> = OnceLock::new();

/// Keeps the rules read at boot. The first call wins. Cold, once.
pub(crate) fn install_rules(config: &SpecialSessionsConfig) {
    if RULES.set(config.clone()).is_err() {
        tracing::debug!("special day rules were already installed; the first ones stay");
    }
}

/// The gate of `strategy` on IST day number `ist_day`. Cold: once per chain
/// build and once per day change.
pub(crate) fn gate_for(ist_day: i64, strategy: &str) -> EntryGate {
    gate_with(RULES.get(), ist_day, strategy, installed_order_day)
}

/// [`gate_for`] over explicit rules and calendar. Pure. A day number with no
/// date is an unknown day, which the gate refuses while the rule is on.
fn gate_with(
    rules: Option<&SpecialSessionsConfig>,
    ist_day: i64,
    strategy: &str,
    order_day: impl FnOnce(chrono::NaiveDate) -> Option<OrderDay>,
) -> EntryGate {
    let Some(rules) = rules else {
        return EntryGate::OFF;
    };
    let day = tickvault_storage::ltt_correction::ist_day_date(ist_day).and_then(order_day);
    EntryGate::for_day(rules, strategy, day)
}

/// 15:30:00 IST, the close the exit watch's configured times are set against.
const ORDINARY_CLOSE_SECS: u32 = 55_800;
const _: () = assert!(ORDINARY_CLOSE_SECS as i64 == super::timing::SESSION_CLOSE_SOD);

/// `config` with its square-off (from which no entry is taken) and last exit
/// as far before the end of `ist_day`'s own session as they are before 15:30
/// on an ordinary day. Unchanged on every other day. Cold: once per chain
/// build and once per day change.
pub(crate) fn exit_times_for(
    config: LiveFillExitWatchConfig,
    ist_day: i64,
) -> LiveFillExitWatchConfig {
    let own = u32::try_from(ist_day).ok().and_then(own_session_on_ist_day);
    exit_times_with(config, own)
}

/// [`exit_times_for`] over an explicit session `[start, end)`. Pure.
pub(crate) fn exit_times_with(
    config: LiveFillExitWatchConfig,
    own_session: Option<(u32, u32)>,
) -> LiveFillExitWatchConfig {
    let Some((start, end)) = own_session else {
        return config;
    };
    let floor = start.min(end);
    let from_end = |secs: u32| {
        end.saturating_sub(ORDINARY_CLOSE_SECS.saturating_sub(secs))
            .max(floor)
    };
    LiveFillExitWatchConfig {
        square_off_secs_of_day_ist: from_end(config.square_off_secs_of_day_ist),
        last_exit_secs_of_day_ist: from_end(config.last_exit_secs_of_day_ist),
        ..config
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::special_days::{DayKind, REASON_CALENDAR_UNKNOWN, REASON_MOCK_SESSION};

    fn rules(on: bool) -> SpecialSessionsConfig {
        SpecialSessionsConfig {
            order_rules_enabled: on,
            ..SpecialSessionsConfig::default()
        }
    }

    fn mock(_: chrono::NaiveDate) -> Option<OrderDay> {
        Some(OrderDay {
            kind: DayKind::Mock,
            windows: None,
        })
    }

    #[test]
    fn test_gate_with_is_open_without_rules_or_with_the_rule_off() {
        assert_eq!(gate_with(None, 20_500, "s", mock), EntryGate::OFF);
        let off = rules(false);
        assert_eq!(gate_with(Some(&off), 20_500, "s", mock), EntryGate::OFF);
    }

    #[test]
    fn test_gate_with_refuses_a_mock_day_and_a_day_it_does_not_know() {
        let on = rules(true);
        let refusal = |gate: EntryGate| gate.refusal(0, 60);
        assert_eq!(
            refusal(gate_with(Some(&on), 20_500, "s", mock)),
            Some(REASON_MOCK_SESSION)
        );
        assert_eq!(
            refusal(gate_with(Some(&on), 20_500, "s", |_| None)),
            Some(REASON_CALENDAR_UNKNOWN)
        );
        assert_eq!(
            refusal(gate_with(Some(&on), i64::MAX, "s", mock)),
            Some(REASON_CALENDAR_UNKNOWN)
        );
    }

    /// The date asked about is the IST date of the day number.
    #[test]
    fn test_gate_with_asks_about_the_ist_date_of_the_day_number() {
        let on = rules(true);
        let mut asked = None;
        let _gate = gate_with(Some(&on), 0, "s", |date| {
            asked = Some(date);
            None
        });
        assert_eq!(asked, chrono::NaiveDate::from_ymd_opt(1970, 1, 1));
    }

    /// 15:10 and 15:30 become 20 and 0 minutes before the special day's end.
    #[test]
    fn test_exit_times_with_counts_back_from_the_special_days_end() {
        let config = LiveFillExitWatchConfig::default();
        let times = |own| {
            let c = exit_times_with(config, own);
            (c.square_off_secs_of_day_ist, c.last_exit_secs_of_day_ist)
        };
        assert_eq!(times(None), (54_600, 55_800));
        assert_eq!(times(Some((33_300, 45_000))), (43_800, 45_000), "12:30");
        assert_eq!(times(Some((49_500, 53_100))), (51_900, 53_100), "14:45");
        assert_eq!(times(Some((64_800, 69_300))), (68_100, 69_300), "19:15");
        // Short session (15 minutes, shorter than the 20-minute square-off lead):
        // square_off clamps to session start instead of firing before the open.
        assert_eq!(times(Some((55_800, 56_700))), (55_800, 56_700), "15m clamp");
        // Nothing else moves.
        let moved = exit_times_with(config, Some((33_300, 45_000)));
        assert_eq!(moved.window_secs, config.window_secs);
    }

    #[test]
    fn test_exit_times_for_an_ordinary_day_keeps_the_config() {
        let config = LiveFillExitWatchConfig::default();
        assert_eq!(exit_times_for(config, 20_594), config);
        assert_eq!(exit_times_for(config, i64::MIN), config);
    }

    /// No test of this crate installs rules, so the chains the other tests
    /// build keep trading.
    #[test]
    fn test_gate_for_is_open_until_boot_installs_rules_that_are_on() {
        if RULES.get().is_none_or(|r| !r.order_rules_enabled) {
            assert_eq!(gate_for(20_500, "s"), EntryGate::OFF);
        }
    }
}
