//! Tests for `contract_clock_check`.

use super::*;
use proptest::prelude::*;
use tickvault_common::contract_clock::ist_midnight_secs;

const EXPIRY: u32 = 20261229;
const LATER: u32 = 20270105;
const H15_30: i64 = 55_800;
const H15_45: i64 = 56_700;

fn midnight() -> i64 {
    ist_midnight_secs(EXPIRY).expect("date")
}

fn row(id: u64, class: &str, expiry: u32) -> ContractRow {
    ContractRow {
        i: id,
        x: "NSE".to_owned(),
        c: class.to_owned(),
        e: expiry,
        s: 100,
        l: "CE".to_owned(),
        u: "X".to_owned(),
        z: 1,
    }
}

fn file() -> Vec<ContractRow> {
    vec![
        row(1, "OPTIDX", EXPIRY),
        row(2, "OPTIDX", EXPIRY),
        row(3, "OPTIDX", LATER),
        row(4, "OPTSTK", EXPIRY),
        row(5, "OPTSTK", LATER),
    ]
}

fn trade(id: u64, secs: i64) -> LastTrade {
    ((id, ExchangeSegment::NseFno), midnight() + secs)
}

fn judge(trades: &[LastTrade]) -> ClockReport {
    let file = file();
    let rows: Vec<&ContractRow> = file.iter().collect();
    judge_last_trades(&rows, trades, EXPIRY, SessionKind::Regular)
}

fn full_day() -> Vec<LastTrade> {
    vec![
        trade(1, H15_30 - 1),
        // Thin: its last trade was half an hour before the close.
        trade(2, H15_30 - 1_800),
        trade(3, H15_45 - 2),
        trade(4, H15_45 - 1),
        trade(5, H15_45 - 900),
    ]
}

#[test]
fn test_judge_last_trades_is_clean_when_every_group_trades_to_its_close() {
    let r = judge(&full_day());
    assert_eq!(r.verdict, ClockVerdict::Clean);
    assert_eq!((r.late_contracts, r.unknown_contracts), (0, 0));
    assert_eq!(
        r.groups,
        [
            Some((midnight() + H15_30 - 1, midnight() + H15_30)),
            Some((midnight() + H15_45 - 2, midnight() + H15_45)),
            Some((midnight() + H15_45 - 1, midnight() + H15_45)),
        ]
    );
}

#[test]
fn test_judge_last_trades_reports_an_expiring_index_trade_after_15_30() {
    let mut day = full_day();
    // Exactly the grace is on time; one second more proves the rule wrong.
    day[0] = trade(1, H15_30 + LATE_TRADE_GRACE_SECS);
    assert_eq!(judge(&day).verdict, ClockVerdict::Clean);
    day[0] = trade(1, H15_30 + LATE_TRADE_GRACE_SECS + 1);
    day[1] = trade(2, H15_45 - 3);
    let r = judge(&day);
    assert_eq!(r.verdict, ClockVerdict::LateTrades);
    assert_eq!(r.late_contracts, 2);
    assert_eq!(r.worst_late, Some(trade(2, H15_45 - 3)));
    // The same second is on time for an option that expires later.
    assert_eq!(
        judge(&[trade(3, H15_30 + 600)]).late_contracts,
        0,
        "a later expiry runs to 15:45"
    );
}

#[test]
fn test_judge_last_trades_judges_quietness_by_group_only() {
    let mut day = full_day();
    day[2] = trade(3, H15_45 - QUIET_GROUP_SECS);
    assert_eq!(judge(&day).verdict, ClockVerdict::Clean);
    day[2] = trade(3, H15_45 - QUIET_GROUP_SECS - 1);
    assert_eq!(judge(&day).verdict, ClockVerdict::QuietEarly);
}

#[test]
fn test_judge_last_trades_never_reads_nothing_as_clean() {
    assert_eq!(judge(&[]).verdict, ClockVerdict::NotJudged);
    let mut day = full_day();
    day.push(trade(99, H15_30));
    let r = judge(&day);
    assert_eq!(r.verdict, ClockVerdict::NotJudged);
    assert_eq!(r.unknown_contracts, 1);
    // A late trade is reported even when another contract is unknown.
    day[0] = trade(1, H15_30 + 60);
    assert_eq!(judge(&day).verdict, ClockVerdict::LateTrades);
    // A special session gives no contract a closing time.
    let file = file();
    let rows: Vec<&ContractRow> = file.iter().collect();
    let r = judge_last_trades(&rows, &full_day(), EXPIRY, SessionKind::Special);
    assert_eq!(r.verdict, ClockVerdict::NotJudged);
    assert_eq!(r.unknown_contracts, 5);
}

#[test]
fn test_audit_columns_carry_the_closes_used_and_the_latest_offender() {
    let mut day = full_day();
    day[0] = trade(1, H15_30 + 61);
    let c = audit_columns(&judge(&day), "ignored");
    assert_eq!(c.verdict, "late_trades");
    assert_eq!(c.late_contracts, 1);
    assert_eq!(
        c.detail,
        "expiring_index=15:31:01/15:30:00;other_index=15:44:58/15:45:00;\
         stock=15:44:59/15:45:00;\
         unknown_contracts=0;latest_late=1/NSE_FNO@15:31:01"
    );
    // A day with no index expiry names no expiring group.
    let c = audit_columns(&judge(&[trade(3, H15_45 - 1)]), "ignored");
    assert_eq!(
        c.detail,
        "other_index=15:44:59/15:45:00;unknown_contracts=0"
    );
    let c = audit_columns(&judge(&[]), "no_trades");
    assert_eq!(c.detail, "unknown_contracts=0;why=no_trades");
    assert_eq!(c.late_contracts, -1, "not judged is not zero late");
}

#[test]
fn test_not_judged_and_as_str_names() {
    let c = not_judged("read_failed");
    assert_eq!((c.verdict, c.late_contracts), ("not_judged", -1));
    assert_eq!(c.detail, "why=read_failed");
    assert_eq!(c.verdict, ClockVerdict::NotJudged.as_str());
    let names: std::collections::BTreeSet<&str> =
        ClockGroup::ALL.iter().map(|g| g.as_str()).collect();
    assert_eq!(names.len(), ClockGroup::ALL.len());
    for (i, g) in ClockGroup::ALL.into_iter().enumerate() {
        assert_eq!(g.index(), i);
    }
}

#[test]
fn test_of_groups_a_contract_by_its_own_expiry_day() {
    let group = |class, expiry| {
        clock_of_row(&row(1, class, expiry), EXPIRY, SessionKind::Regular)
            .map(|c| ClockGroup::of(&c))
    };
    assert_eq!(group("OPTIDX", EXPIRY), Ok(ClockGroup::ExpiringIndex));
    assert_eq!(group("OPTIDX", LATER), Ok(ClockGroup::OtherIndex));
    assert_eq!(group("OPTSTK", EXPIRY), Ok(ClockGroup::Stock));
    assert_eq!(group("OPTSTK", LATER), Ok(ClockGroup::Stock));
}

#[test]
fn test_last_trade_sql_reads_one_bounded_hour_of_the_day() {
    let day = NaiveDate::from_ymd_opt(2026, 12, 29).expect("date");
    let sql = last_trade_sql(day);
    assert!(sql.contains("from ticks where ts >= '2026-12-29T14:45:00.000000Z'"));
    assert!(sql.contains("ts < '2026-12-29T15:45:00.000000Z'"));
    assert!(sql.contains("feed = 'dhan'"));
    assert!(sql.contains("group by security_id, segment limit 100001"));
}

#[test]
fn test_parse_last_trades_keeps_the_segment_and_refuses_a_damaged_answer() {
    let body = r#"{"dataset":[[1,"NSE_FNO",1700000000999999],[1,"BSE_FNO",1700000001000000]]}"#;
    assert_eq!(
        parse_last_trades(body),
        Ok(vec![
            ((1, ExchangeSegment::NseFno), 1_700_000_000),
            ((1, ExchangeSegment::BseFno), 1_700_000_001),
        ])
    );
    assert_eq!(parse_last_trades(r#"{"dataset":[]}"#), Ok(Vec::new()));
    for bad in [
        "",
        "{}",
        r#"{"dataset":[[1,"NSE_FNO"]]}"#,
        r#"{"dataset":[[1,"NSE_FNO",null]]}"#,
        r#"{"dataset":[["x","NSE_FNO",1]]}"#,
        r#"{"dataset":[[1,"NOPE",1]]}"#,
        r#"{"dataset":[[1,"NSE_FNO",1],[]]}"#,
    ] {
        assert!(parse_last_trades(bad).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn test_check_closing_times_says_why_it_could_not_judge() {
    let cfg = QuestDbConfig {
        host: "127.0.0.1".to_string(),
        http_port: 1,
        pg_port: 1,
        ilp_port: 1,
    };
    let day = NaiveDate::from_ymd_opt(2026, 12, 29).expect("date");
    let c = check_closing_times(&cfg, day, None).await;
    assert_eq!(c.detail, "why=artifact_missing");
    let c = check_closing_times(&cfg, day, Some(&file())).await;
    assert_eq!(c.verdict, "not_judged");
    assert_eq!(c.detail, "why=read_failed");
}

/// The evening task runs it and stores its answer.
#[test]
fn test_the_evening_check_stores_the_clock_columns() {
    let me = include_str!("expiry_scope_check.rs");
    assert!(me.contains("contract_clock_check::check_closing_times("));
    assert!(me.contains("\n        clock,\n"));
}

proptest! {
    /// Any trade more than the grace past its own contract's close is
    /// reported, no other trade ever is, and the order of the rows changes
    /// nothing.
    #[test]
    fn proptest_judge_last_trades_finds_exactly_the_late_contracts(
        secs in prop::collection::vec(52_200_i64..56_700, 5),
    ) {
        let mut day: Vec<LastTrade> =
            (1_u64..6).zip(&secs).map(|(id, s)| trade(id, *s)).collect();
        let late = day
            .iter()
            .filter(|(key, at)| {
                let close = if key.0 <= 2 { H15_30 } else { H15_45 };
                at - midnight() > close + LATE_TRADE_GRACE_SECS
            })
            .count();
        let r = judge(&day);
        prop_assert_eq!(r.late_contracts, late);
        prop_assert_eq!(r.verdict == ClockVerdict::LateTrades, late > 0);
        day.reverse();
        let back = judge(&day);
        prop_assert_eq!((back.verdict, back.groups), (r.verdict, r.groups));
    }
}
