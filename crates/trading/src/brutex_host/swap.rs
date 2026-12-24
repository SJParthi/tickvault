//! The swap rule (decision 5): a new version or snapshot goes live only before
//! the market opens, never mid-session. Pure; the clock comes in as arguments.

// O(1) EXEMPT: begin — cold path: runs once before the market opens (or in the dry-run CLI), never per tick. The strategy crate behind `engine::StrategyEngine` carries the hot-path contract (R4–R6).
use super::Refusal;

/// 09:00:00 IST, seconds of day: the pre-open starts here, so no swap at or after it.
pub const SWAP_DEADLINE_SECS_OF_DAY_IST: u32 = 9 * 3600;

/// Whether a swap may happen now.
///
/// - Session day (`TradingCalendar::is_session_day`: a trading day, or a
///   Muhurat or drill session on a weekend or holiday): only strictly before
///   09:00:00 IST of that day. `is_trading_day` alone would let a version
///   change in the middle of a Muhurat session.
/// - Any other day: any time (no session).
/// - `secs_of_day_ist` outside `0..86_400` is refused (a bad clock is never trusted).
pub fn may_swap(is_session_day: bool, secs_of_day_ist: u32) -> Result<(), Refusal> {
    if secs_of_day_ist >= 86_400 {
        return Err(Refusal::Swap(format!(
            "clock reading {secs_of_day_ist} is not a time of day"
        )));
    }
    if !is_session_day || secs_of_day_ist < SWAP_DEADLINE_SECS_OF_DAY_IST {
        Ok(())
    } else {
        Err(Refusal::Swap(
            "the market session has started; the new version waits for the next pre-open"
                .to_owned(),
        ))
    }
}

/// Applies a load outcome: a newly accepted version or snapshot replaces the
/// live one only when [`may_swap`] allows; otherwise the current one stays and
/// the new one waits for the next pre-open. Returns what is live and the events.
#[must_use]
pub fn apply(
    outcome: super::loader::LoadOutcome,
    current: Option<&super::loader::Accepted>,
    is_session_day: bool,
    secs_of_day_ist: u32,
    at_ist: &str,
) -> (
    Option<super::loader::Accepted>,
    Vec<super::audit::AuditEvent>,
) {
    use super::audit::{AuditEvent, AuditKind};
    let mut events = outcome.events;
    if !outcome.changed {
        return (outcome.live, events);
    }
    let Some(new) = outcome.live else {
        return (None, events);
    };
    let event = |kind, detail: String| AuditEvent {
        at_ist: at_ist.to_owned(),
        kind,
        strategy: new.strategy.clone(),
        version: Some(new.version),
        params_date: new.params.as_ref().map(|(d, _)| d.clone()),
        universe_date: new.universe_date.clone(),
        detail,
    };
    match may_swap(is_session_day, secs_of_day_ist) {
        Ok(()) => {
            let from = current.map_or_else(|| "nothing".to_owned(), |c| format!("v{}", c.version));
            events.push(event(AuditKind::Swapped, format!("now live (was {from})")));
            (Some(new), events)
        }
        Err(r) => {
            events.push(event(AuditKind::SwapRefused, r.to_string()));
            (current.cloned(), events)
        }
    }
}

/// Applies a load outcome AND reconciles the live [`super::engine::StrategyEngine`]:
/// ONLY when the swap is refused (`SwapRefused`, where `load` left `engine`
/// configured with the refused candidate), restores `engine` back to `current`
/// so a refused candidate can never remain configured on the live engine (and
/// without needlessly re-configuring/wiping an already-live or untouched engine).
/// Fails closed (`(None, events)`) if restoring `engine` fails.
#[must_use]
pub fn apply_with_engine<E: super::engine::StrategyEngine + ?Sized>(
    outcome: super::loader::LoadOutcome,
    current: Option<&super::loader::Accepted>,
    engine: &mut E,
    is_session_day: bool,
    secs_of_day_ist: u32,
    at_ist: &str,
) -> (
    Option<super::loader::Accepted>,
    Vec<super::audit::AuditEvent>,
) {
    let (live, mut events) = apply(outcome, current, is_session_day, secs_of_day_ist, at_ist);
    if events
        .last()
        .is_some_and(|e| e.kind == super::audit::AuditKind::SwapRefused)
    {
        match live {
            Some(ref active) => {
                if let Err(err) = engine.configure(
                    &active.recipe,
                    active.params.as_ref().map(|(_, s)| s),
                    &active.instruments,
                ) {
                    engine.reset();
                    events.push(super::audit::AuditEvent {
                        at_ist: at_ist.to_owned(),
                        kind: super::audit::AuditKind::Refused,
                        strategy: active.strategy.clone(),
                        version: Some(active.version),
                        params_date: active.params.as_ref().map(|(d, _)| d.clone()),
                        universe_date: active.universe_date.clone(),
                        detail: format!("engine reconcile after swap decision failed: {err}"),
                    });
                    return (None, events);
                }
            }
            None => {
                // No previous live version to restore: clear/disarm the engine so
                // the refused candidate that `load` configured can never stay active.
                engine.reset();
            }
        }
    }
    (live, events)
}
// O(1) EXEMPT: end
