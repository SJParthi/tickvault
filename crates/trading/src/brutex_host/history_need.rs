//! How much history a strategy needs before it may open a trade
//! (`recipe.json`, block `history_needed`; contract §2.3).
//!
//! brutex works these numbers out (its readiness rule for recursive averages
//! and its session counts) and publishes them. tickvault only obeys them: it
//! never guesses a missing one. A recipe without the block reads as UNKNOWN,
//! and with `[live_fill] require_warm_history` on, unknown means no entries.

// O(1) EXEMPT: begin — cold path: read once before the market opens, never per tick.

/// Most sessions a recipe may ask for (about two years of trading days).
pub const MAX_NEED_SESSIONS: u32 = 520;
/// Most candles of one timeframe a recipe may ask for (520 sessions of 375
/// one-minute candles).
pub const MAX_NEED_BARS: u32 = 195_000;

/// What to do with a special session (Muhurat) that falls inside the history
/// window. There is no default: brutex must say what its backtest did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SpecialSessions {
    /// Its candles are not fed.
    Skip,
    /// Its candles are fed, but it never counts as a session.
    Feed,
}

/// The history one timeframe needs. Both numbers must be met.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct TimeframeNeed {
    /// One of the recipe's `timeframes`.
    pub timeframe: String,
    /// Closed candles before the first live one.
    pub bars: u32,
    /// Completed regular sessions before today.
    pub sessions: u32,
}

/// The `history_needed` block.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryNeeded {
    /// Most one-minute candles an instrument may lack in one regular session
    /// of the window. More, and that instrument stays not ready.
    pub max_missing_minutes_per_session: u32,
    pub special_sessions: SpecialSessions,
    /// Exactly one row per recipe timeframe (`bars` 0 and `sessions` 0 mean
    /// that timeframe needs nothing).
    pub timeframes: Vec<TimeframeNeed>,
}

impl HistoryNeeded {
    /// The row of `timeframe`. O(timeframes).
    #[must_use]
    pub fn need_of(&self, timeframe: &str) -> Option<&TimeframeNeed> {
        self.timeframes.iter().find(|n| n.timeframe == timeframe)
    }

    /// Checks the block against the recipe's timeframes.
    ///
    /// # Errors
    /// A timeframe missing, unknown or listed twice, or a number past its
    /// bound.
    pub fn check(&self, timeframes: &[String]) -> Result<(), String> {
        for tf in timeframes {
            match self
                .timeframes
                .iter()
                .filter(|n| n.timeframe == *tf)
                .count()
            {
                1 => {}
                0 => return Err(format!("history_needed has no row for timeframe {tf:?}")),
                n => return Err(format!("history_needed lists timeframe {tf:?} {n} times")),
            }
        }
        for n in &self.timeframes {
            if !timeframes.contains(&n.timeframe) {
                return Err(format!(
                    "history_needed names {:?}, which is not a recipe timeframe",
                    n.timeframe
                ));
            }
            if n.sessions > MAX_NEED_SESSIONS || n.bars > MAX_NEED_BARS {
                return Err(format!(
                    "history_needed for {:?} asks for {} candles and {} sessions, at most \
                     {MAX_NEED_BARS} and {MAX_NEED_SESSIONS}",
                    n.timeframe, n.bars, n.sessions
                ));
            }
        }
        Ok(())
    }
}
// O(1) EXEMPT: end

#[cfg(test)]
mod tests {
    use super::*;

    fn block(rows: &[(&str, u32, u32)]) -> HistoryNeeded {
        HistoryNeeded {
            max_missing_minutes_per_session: 0,
            special_sessions: SpecialSessions::Skip,
            timeframes: rows
                .iter()
                .map(|&(tf, bars, sessions)| TimeframeNeed {
                    timeframe: tf.to_owned(),
                    bars,
                    sessions,
                })
                .collect(),
        }
    }

    #[test]
    fn test_check_wants_exactly_one_bounded_row_per_timeframe() {
        let tfs = vec!["1m".to_owned(), "5m".to_owned()];
        assert!(block(&[("1m", 891, 20), ("5m", 0, 0)]).check(&tfs).is_ok());
        assert!(block(&[("1m", 1, 1)]).check(&tfs).is_err());
        assert!(
            block(&[("1m", 1, 1), ("1m", 1, 1), ("5m", 0, 0)])
                .check(&tfs)
                .is_err()
        );
        assert!(
            block(&[("1m", 1, 1), ("5m", 0, 0), ("60m", 1, 1)])
                .check(&tfs)
                .is_err()
        );
        assert!(
            block(&[("1m", MAX_NEED_BARS + 1, 1), ("5m", 0, 0)])
                .check(&tfs)
                .is_err()
        );
        assert!(
            block(&[("1m", 1, MAX_NEED_SESSIONS + 1), ("5m", 0, 0)])
                .check(&tfs)
                .is_err()
        );
    }

    #[test]
    fn test_need_of_finds_the_row_of_a_timeframe() {
        let b = block(&[("1m", 7, 2)]);
        assert_eq!(b.need_of("1m").map(|n| n.bars), Some(7));
        assert!(b.need_of("5m").is_none());
    }

    /// A recipe may leave the block out (unknown), but a bad block refuses it.
    #[test]
    fn test_parse_recipe_reads_and_checks_history_needed() {
        use super::super::recipe::parse_recipe;
        const SHA: &str = "4bbd37df547b38f47a14d8e1b970df85540a395f";
        let recipe = |extra: &str| {
            format!(
                r#"{{"schema":"tickvault-strategy-recipe/1","name":"toy","version":1,"status":"approved","approved_by":"t","approved_at_ist":"t","brutex_commit":"{SHA}","dynamic":true,"timeframes":["1m"],"settings":{{}},"backtest":{{}}{extra}}}"#
            )
        };
        let block = |tf: &str| {
            format!(
                r#","history_needed":{{"max_missing_minutes_per_session":0,"special_sessions":"skip","timeframes":[{{"timeframe":"{tf}","bars":5,"sessions":1}}]}}"#
            )
        };
        let parse = |json: String| parse_recipe(json.as_bytes(), 1, SHA);
        assert_eq!(parse(recipe("")).expect("no block").history_needed, None);
        let good = parse(recipe(&block("1m"))).expect("good block");
        assert_eq!(good.history_needed.map(|h| h.timeframes[0].bars), Some(5));
        assert!(parse(recipe(&block("5m"))).is_err());
    }

    /// Nothing is guessed: a missing number, a missing special-session rule or
    /// a misspelt field refuses the block.
    #[test]
    fn test_history_needed_json_has_no_defaults() {
        let ok = r#"{"max_missing_minutes_per_session":5,"special_sessions":"skip","timeframes":[{"timeframe":"1m","bars":891,"sessions":20}]}"#;
        assert!(serde_json::from_str::<HistoryNeeded>(ok).is_ok());
        for bad in [
            r#"{"special_sessions":"skip","timeframes":[]}"#,
            r#"{"max_missing_minutes_per_session":5,"timeframes":[]}"#,
            r#"{"max_missing_minutes_per_session":5,"special_sessions":"maybe","timeframes":[]}"#,
            r#"{"max_missing_minutes_per_session":5,"special_sessions":"feed","timeframes":[{"timeframe":"1m","bars":1}]}"#,
            r#"{"max_missing_minutes_per_session":5,"special_sessions":"feed","timeframes":[],"typo":1}"#,
            r#"{"max_missing_minutes_per_session":-1,"special_sessions":"feed","timeframes":[]}"#,
        ] {
            assert!(serde_json::from_str::<HistoryNeeded>(bad).is_err(), "{bad}");
        }
    }
}
