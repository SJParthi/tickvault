//! The option maths, checked on this machine each morning: brutex's own code
//! against answers worked out without it (`crate::brutex_tools`).

use tickvault_common::premarket::{LineState, MorningLine};

use super::line;

const TITLE: &str = "Option maths";

/// A few dozen microseconds; six of the questions search for a volatility,
/// which is not O(1) but is bounded.
#[must_use]
pub fn lines() -> Vec<MorningLine> {
    vec![judge(crate::brutex_tools::known_answer_mismatches())]
}

fn judge(wrong: Vec<String>) -> MorningLine {
    if wrong.is_empty() {
        return line(
            TITLE,
            LineState::Good,
            "Volatility, Greeks and distance from the money gave the right answer to every test \
             question.",
        );
    }
    let mut out = line(
        TITLE,
        LineState::NeedsLook,
        format!(
            "{} test questions got a wrong answer. Do not trust the volatility and Greeks today.",
            wrong.len()
        ),
    );
    out.details = wrong;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lines_are_good_on_this_machine_and_one_wrong_answer_is_not() {
        assert_eq!(lines()[0].state, LineState::Good);
        let bad = judge(vec!["want 1, got 2".to_owned()]);
        assert_eq!(bad.state, LineState::NeedsLook);
        assert_eq!(bad.details, ["want 1, got 2"]);
    }
}
