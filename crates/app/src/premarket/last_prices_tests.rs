#![cfg(test)]
//! Tests of [`super`].

use super::super::tests::morning;
use super::*;

fn day(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).expect("a date")
}

fn listened() -> HashMap<Key, String> {
    HashMap::from([
        ((13, "IDX_I".to_owned()), "NIFTY".to_owned()),
        // One id on two segments is two instruments.
        ((13, "NSE_EQ".to_owned()), "ABB".to_owned()),
    ])
}

#[test]
fn test_judge_keeps_one_id_on_two_segments_apart() {
    let nifty = HashSet::from([(13, "IDX_I".to_owned())]);
    let last = day(2026, 12, 23);
    let some = judge(last, &listened(), &nifty);
    assert_eq!(some.state, LineState::NeedsLook);
    assert!(some.text.starts_with("1 of 2 shares"), "{}", some.text);
    assert!(some.text.ends_with("the end of 23 Dec 2026."));
    assert_eq!(some.details, ["None for: ABB"]);
    let all: HashSet<Key> = listened().into_keys().collect();
    assert_eq!(judge(last, &listened(), &all).state, LineState::Good);
    let none = judge(last, &HashMap::new(), &all);
    assert_eq!(none.state, LineState::NeedsLook, "nothing is never good");
}

#[test]
fn test_last_bars_sql_reads_one_day_and_a_muhurat_day_whole() {
    let c = morning(day(2026, 12, 24)).calendar;
    let sql = last_bars_sql(day(2026, 12, 31), &c, &listened());
    assert!(sql.contains("ts >= '2026-12-31T14:15:00.000000Z' AND ts < '2027-01-01T00:00:00"));
    assert!(sql.contains("segment IN ('IDX_I','NSE_EQ')") && sql.contains("feed = 'dhan'"));
    assert!(sql.ends_with("LIMIT 25000"));
    assert!(last_bars_sql(day(2026, 11, 8), &c, &listened()).contains("'2026-11-08T00:00:00"));
}

#[test]
fn test_parse_reads_pairs_and_refuses_anything_else() {
    let got = parse(br#"{"columns":[],"dataset":[[13,"IDX_I"],[25,"IDX_I"]],"count":2}"#);
    assert_eq!(got.map(|s| s.len()), Ok(2));
    assert!(parse(br#"{"error":"table does not exist"}"#).is_err());
    assert!(parse(br#"{"dataset":[[null,"IDX_I"]]}"#).is_err());
}

#[tokio::test]
async fn test_last_prices_line_is_not_known_without_a_list_or_a_database() {
    let line = last_prices_line(&morning(day(2098, 1, 7))).await;
    assert_eq!(line.state, LineState::NotKnown);
    let nobody = QuestDbConfig {
        host: "127.0.0.1".to_owned(),
        http_port: 1,
        pg_port: 1,
        ilp_port: 1,
    };
    assert!(ask(&nobody, "SELECT 1").await.is_err());
}

#[test]
fn test_answered_keeps_only_a_good_answer_of_the_same_day() {
    let check = |state| MorningCheck {
        day: day(2026, 12, 24),
        at_ist_secs: 0,
        lines: vec![line(TITLE, state, "x")],
    };
    let good = check(LineState::Good);
    assert!(answered(Some(&good), day(2026, 12, 24)).is_some());
    assert!(answered(Some(&good), day(2026, 12, 28)).is_none());
    assert!(answered(Some(&check(LineState::NeedsLook)), day(2026, 12, 24)).is_none());
    assert!(answered(None, day(2026, 12, 24)).is_none());
}

#[test]
fn test_wave58_giftnifty_idx_i_exempt_from_last_prices_bar_check_but_same_id_on_nse_eq_is_not() {
    let last = day(2026, 12, 30);
    let gift_id = tickvault_common::constants::GIFTNIFTY_INDEX_SECURITY_ID;

    assert!(is_non_ticking_spot(gift_id, "IDX_I"));
    assert!(!is_non_ticking_spot(gift_id, "NSE_EQ"));
    assert!(!is_non_ticking_spot(13, "IDX_I"));

    // Quote 73: listened contains NIFTY + GIFTNIFTY (IDX_I); only NIFTY has a 14:15 bar.
    let listened_with_gift = HashMap::from([
        ((13, "IDX_I".to_owned()), "NIFTY".to_owned()),
        ((gift_id, "IDX_I".to_owned()), "GIFTNIFTY".to_owned()),
    ]);
    let have_nifty = HashSet::from([(13, "IDX_I".to_owned())]);
    let res = judge(last, &listened_with_gift, &have_nifty);
    assert_eq!(res.state, LineState::Good);
    assert!(res.text.starts_with("1 of 1 shares"), "{}", res.text);
    assert!(res.details.is_empty(), "{:?}", res.details);

    // Same numeric security_id on NSE_EQ is a different instrument and MUST still require a bar.
    let listened_with_eq_5024 = HashMap::from([
        ((13, "IDX_I".to_owned()), "NIFTY".to_owned()),
        ((gift_id, "IDX_I".to_owned()), "GIFTNIFTY".to_owned()),
        ((gift_id, "NSE_EQ".to_owned()), "EQ5024".to_owned()),
    ]);
    let eq_missing = judge(last, &listened_with_eq_5024, &have_nifty);
    assert_eq!(eq_missing.state, LineState::NeedsLook);
    assert!(
        eq_missing.text.starts_with("1 of 2 shares"),
        "{}",
        eq_missing.text
    );
    assert_eq!(eq_missing.details, ["None for: EQ5024"]);

    // Listened containing ONLY GIFTNIFTY leaves 0 expected instruments ("nothing is never good").
    let only_gift = HashMap::from([((gift_id, "IDX_I".to_owned()), "GIFTNIFTY".to_owned())]);
    assert_eq!(
        judge(last, &only_gift, &have_nifty).state,
        LineState::NeedsLook
    );
}
