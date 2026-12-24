//! The morning check's lines, as the page reads them.
//!
//! The app collects them (`crates/app/src/premarket`). They report only: no
//! line blocks, sizes or changes an order, and none is a phone message.

use std::sync::Arc;

use arc_swap::ArcSwapOption;
use chrono::NaiveDate;

/// What a line says about its subject.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineState {
    Good,
    NeedsLook,
    /// The source is missing or not read yet. Never shown as good.
    NotKnown,
}

impl LineState {
    /// In plain words.
    #[must_use]
    pub const fn plain(self) -> &'static str {
        match self {
            Self::Good => "OK",
            Self::NeedsLook => "LOOK",
            Self::NotKnown => "NOT KNOWN",
        }
    }
}

/// One subject of the morning check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MorningLine {
    /// What it is about: "Ban list".
    pub title: &'static str,
    pub state: LineState,
    /// One plain sentence.
    pub text: String,
    /// More to show under it, one entry a line.
    pub details: Vec<String>,
}

impl MorningLine {
    /// A line whose source was not read.
    #[must_use]
    pub fn not_known(title: &'static str, text: &str) -> Self {
        Self {
            title,
            state: LineState::NotKnown,
            text: text.to_owned(),
            details: Vec::new(),
        }
    }
}

/// One look at everything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MorningCheck {
    pub day: NaiveDate,
    /// When it was collected, IST epoch seconds.
    pub at_ist_secs: i64,
    pub lines: Vec<MorningLine>,
}

static LATEST: ArcSwapOption<MorningCheck> = ArcSwapOption::const_empty();

/// Makes `check` the one the page shows. One pointer swap.
pub fn publish_morning_check(check: Arc<MorningCheck>) {
    LATEST.store(Some(check));
}

/// The newest check, `None` until the first. It carries its own day.
#[must_use]
pub fn latest_morning_check() -> Option<Arc<MorningCheck>> {
    LATEST.load_full()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_not_known_is_never_plain_ok() {
        let line = MorningLine::not_known("Ban list", "Not read yet.");
        assert_eq!(line.state, LineState::NotKnown);
        assert_eq!(line.state.plain(), "NOT KNOWN");
        assert_eq!(LineState::Good.plain(), "OK");
        assert_eq!(LineState::NeedsLook.plain(), "LOOK");
        assert!(line.details.is_empty());
    }

    #[test]
    fn test_publish_morning_check_then_latest_morning_check() {
        let check = Arc::new(MorningCheck {
            day: NaiveDate::from_ymd_opt(2026, 12, 24).expect("a date"),
            at_ist_secs: 1,
            lines: vec![],
        });
        publish_morning_check(Arc::clone(&check));
        assert_eq!(latest_morning_check(), Some(check));
    }
}
