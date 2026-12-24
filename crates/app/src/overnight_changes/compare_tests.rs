use super::*;
use proptest::prelude::*;

const TODAY: u32 = 20_261_224;
const NEAR: u32 = 20_261_229;
const NEXT: u32 = 20_270_127;

fn row(
    id: u64,
    class: &str,
    name: &str,
    expiry: u32,
    side: &str,
    strike: i64,
    lot: u32,
) -> ContractRow {
    ContractRow {
        i: id,
        x: "NSE".to_owned(),
        c: class.to_owned(),
        e: expiry,
        s: strike,
        l: side.to_owned(),
        u: name.to_owned(),
        z: lot,
    }
}

/// A future and `strikes` calls and puts of one stock in one expiry.
fn stock(name: &str, first_id: u64, expiry: u32, strikes: &[i64], lot: u32) -> Vec<ContractRow> {
    let mut out = vec![row(first_id, "FUTSTK", name, expiry, "", 0, lot)];
    for (id, s) in (first_id + 1..).step_by(2).zip(strikes) {
        out.push(row(id, "OPTSTK", name, expiry, "CE", *s, lot));
        out.push(row(id + 1, "OPTSTK", name, expiry, "PE", *s, lot));
    }
    out
}

/// 90,000 to 110,000 paise in steps of 1,000: 21 strikes.
fn ladder() -> Vec<i64> {
    (90..=110).map(|k| k * 1_000).collect()
}

fn run(before: &[ContractRow], today: &[ContractRow]) -> Findings {
    compare(&digest(before, TODAY), &digest(today, TODAY))
}

fn kinds(f: &Findings, name: &str) -> Vec<ChangeKind> {
    f.names
        .get(name)
        .map(|c| c.iter().map(|c| c.kind).collect())
        .unwrap_or_default()
}

#[test]
fn test_compare_an_ordinary_morning_finds_nothing() {
    let mut before = stock("SAIL", 100, NEAR, &ladder(), 4_700);
    // An expiry that ended last session, with its id given to a new contract.
    before.push(row(9_000, "OPTSTK", "SAIL", 20_261_223, "CE", 5_000, 4_700));
    let mut today = stock("SAIL", 100, NEAR, &ladder(), 4_700);
    today.push(row(9_000, "OPTSTK", "SAIL", NEXT, "CE", 5_000, 4_700));
    // New strikes at the top, one dropped at the bottom.
    today.retain(|r| r.s != 90_000);
    today.push(row(500, "OPTSTK", "SAIL", NEAR, "CE", 111_000, 4_700));
    let f = run(&before, &today);
    assert!(f.names.is_empty(), "{f:?}");
    assert_eq!((f.strikes_added, f.strikes_dropped), (1, 2));
    assert_eq!(f.names_compared, 1);
}

#[test]
fn test_compare_a_split_with_kept_ids_and_with_new_ids() {
    // One share becomes five: strikes / 5, lot x 5.
    let old = stock("SAIL", 100, NEAR, &ladder(), 1_000);
    let fifth: Vec<i64> = ladder().iter().map(|s| s / 5).collect();
    for first_id in [100, 700] {
        let f = run(&old, &stock("SAIL", first_id, NEAR, &fifth, 5_000));
        assert_eq!(kinds(&f, "SAIL"), [ChangeKind::SplitLike], "{first_id}");
        let c = &f.names["SAIL"][0];
        assert_eq!((c.old_lot, c.new_lot), (Some(1_000), Some(5_000)));
        assert_eq!(c.expiry, Some(NEAR));
    }
}

/// The dormant old rule called a halved lot a split and missed a doubled one.
/// Both directions are one shape here, and a lot revision alone is not one.
#[test]
fn test_compare_a_reverse_split_and_a_plain_lot_revision() {
    let old = stock("X", 100, NEAR, &ladder(), 1_000);
    let tenfold: Vec<i64> = ladder().iter().map(|s| s * 10).collect();
    let f = run(&old, &stock("X", 100, NEAR, &tenfold, 100));
    assert_eq!(kinds(&f, "X"), [ChangeKind::SplitLike]);
    for lot in [500, 2_000, 1_050] {
        let f = run(&old, &stock("X", 100, NEAR, &ladder(), lot));
        assert_eq!(kinds(&f, "X"), [ChangeKind::LotRevision], "{lot}");
    }
}

#[test]
fn test_compare_a_dividend_shift_is_proved_only_by_kept_ids() {
    let old = stock("VEDL", 100, NEAR, &ladder(), 1_150);
    let lower: Vec<i64> = ladder().iter().map(|s| s - 1_950).collect();
    let f = run(&old, &stock("VEDL", 100, NEAR, &lower, 1_150));
    assert_eq!(kinds(&f, "VEDL"), [ChangeKind::StrikesShifted]);
    let c = &f.names["VEDL"][0];
    assert_eq!(
        (c.old_strike_paise, c.new_strike_paise),
        (Some(90_000), Some(88_050))
    );
    // New ids: relabelled, but no amount is claimed.
    let f = run(&old, &stock("VEDL", 700, NEAR, &lower, 1_150));
    assert_eq!(kinds(&f, "VEDL"), [ChangeKind::StrikesChanged]);
    assert_eq!(f.names["VEDL"][0].old_strike_paise, None);
}

/// Only one expiry changed; the untouched one stays out of the finding.
#[test]
fn test_compare_judges_each_expiry_by_itself() {
    let mut old = stock("X", 100, NEAR, &ladder(), 1_000);
    old.extend(stock("X", 300, NEXT, &ladder(), 1_000));
    let half: Vec<i64> = ladder().iter().map(|s| s / 2).collect();
    let mut new = stock("X", 100, NEAR, &ladder(), 1_000);
    new.extend(stock("X", 300, NEXT, &half, 2_000));
    let f = run(&old, &new);
    assert_eq!(kinds(&f, "X"), [ChangeKind::SplitLike]);
    assert_eq!(f.names["X"][0].expiry, Some(NEXT));
}

#[test]
fn test_compare_ids_reissued_and_reused() {
    let old = stock("X", 100, NEAR, &ladder(), 1_000);
    let f = run(&old, &stock("X", 700, NEAR, &ladder(), 1_000));
    assert_eq!(kinds(&f, "X"), [ChangeKind::Reissued]);
    // X's ids now belong to Y while X's contracts live on under new ids.
    let mut old = old;
    old.extend(stock("Y", 300, NEXT, &ladder(), 1_000));
    let mut new = stock("X", 700, NEAR, &ladder(), 1_000);
    new.extend(stock("Y", 300, NEXT, &ladder(), 1_000));
    new.push(row(101, "OPTSTK", "Y", NEXT, "CE", 200_000, 1_000));
    let f = run(&old, &new);
    assert_eq!(kinds(&f, "X"), [ChangeKind::Reissued, ChangeKind::IdReused]);
    assert!(kinds(&f, "Y").is_empty());
}

#[test]
fn test_compare_an_expiry_that_vanished_or_moved() {
    let mut old = stock("X", 100, NEAR, &ladder(), 1_000);
    old.extend(stock("X", 300, NEXT, &ladder(), 1_000));
    let f = run(&old, &stock("X", 100, NEAR, &ladder(), 1_000));
    assert_eq!(kinds(&f, "X"), [ChangeKind::ExpiryGone]);
    let mut new = stock("X", 100, NEAR, &ladder(), 1_000);
    new.extend(stock("X", 300, NEXT - 1, &ladder(), 1_000));
    let f = run(&old, &new);
    assert_eq!(kinds(&f, "X"), [ChangeKind::ExpiryMoved]);
    assert!(f.names["X"][0].detail.contains("20270126"));
}

#[test]
fn test_compare_new_gone_and_renamed_names() {
    let mut old = stock("OLDNAME", 100, NEAR, &ladder(), 1_000);
    old.extend(stock("LEFT", 300, NEAR, &ladder(), 1_000));
    let mut new = stock("NEWNAME", 100, NEAR, &ladder(), 1_000);
    new.extend(stock("JOINED", 500, NEAR, &ladder(), 1_000));
    let f = run(&old, &new);
    assert_eq!(kinds(&f, "NEWNAME"), [ChangeKind::Renamed]);
    assert_eq!(f.names["NEWNAME"][0].detail, "was OLDNAME");
    assert_eq!(kinds(&f, "JOINED"), [ChangeKind::FirstSeen]);
    assert_eq!(kinds(&f, "LEFT"), [ChangeKind::ContractsGone]);
    assert!(kinds(&f, "OLDNAME").is_empty());
}

#[test]
fn test_compare_lots_missing_mixed_and_doubled_rows() {
    let old = stock("X", 100, NEAR, &ladder(), 1_000);
    let f = run(&old, &stock("X", 100, NEAR, &ladder(), 0));
    assert_eq!(kinds(&f, "X"), [ChangeKind::LotUnknown]);
    let mut mixed = stock("X", 100, NEAR, &ladder(), 1_000);
    mixed[3].z = 2_000;
    assert_eq!(kinds(&run(&old, &mixed), "X"), [ChangeKind::MixedLots]);
    // Mixed the same way on both days is that expiry's ordinary state.
    assert!(run(&mixed, &mixed).names.is_empty());
    // One id on two contracts, then the very same row twice.
    let mut twice = stock("X", 100, NEAR, &ladder(), 1_000);
    twice.push(row(101, "OPTSTK", "X", NEAR, "CE", 120_000, 1_000));
    assert!(kinds(&run(&old, &twice), "X").contains(&ChangeKind::DuplicateContract));
    let mut same = stock("X", 100, NEAR, &ladder(), 1_000);
    same.push(same[4].clone());
    assert!(run(&old, &same).names.is_empty());
}

#[test]
fn test_digest_counts_unusable_rows_and_segment_of_keeps_exchanges_apart() {
    let mut rows = stock("X", 100, NEAR, &ladder(), 1_000);
    let usable = rows.len();
    rows.push(row(900, "OPTSTK", "", NEAR, "CE", 1_000, 1));
    rows.push(row(901, "OPTSTK", "X", NEAR, "", 1_000, 1));
    rows.push(row(0, "OPTSTK", "X", NEAR, "CE", 2_000, 1));
    let mut other = row(902, "OPTCUR", "USDINR", NEAR, "CE", 1_000, 1);
    other.x = "MCX".to_owned();
    rows.push(other);
    let d = digest(&rows, TODAY);
    assert_eq!((d.contracts, d.unusable), (usable, 4));
    // The same id on BSE is another contract, never a repeat.
    let mut bse = row(101, "OPTIDX", "SENSEX", NEAR, "CE", 8_000_000, 20);
    bse.x = "BSE".to_owned();
    rows.push(bse);
    let d = digest(&rows, TODAY);
    assert_eq!(d.contracts, usable + 1);
    assert_eq!(segment_of("BSE"), Some(ExchangeSegment::BseFno));
    assert_eq!(segment_of("MCX"), None);
}

#[test]
fn test_comparable_refuses_an_empty_or_cut_file() {
    let whole = digest(&stock("X", 100, NEAR, &ladder(), 1_000), TODAY);
    let cut = digest(&stock("X", 100, NEAR, &ladder()[..5], 1_000), TODAY);
    let empty = digest(&[], TODAY);
    assert_eq!(comparable(&whole, &whole), Ok(()));
    for (a, b) in [
        (&whole, &cut),
        (&cut, &whole),
        (&whole, &empty),
        (&empty, &whole),
    ] {
        assert!(comparable(a, b).is_err());
    }
}

fn share(id: u64, symbol: &str, isin: &str) -> Share {
    Share {
        id,
        symbol: symbol.to_owned(),
        isin: isin.to_owned(),
    }
}

#[test]
fn test_compare_shares_names_each_kind_of_change() {
    let before = [
        share(1, "A", "INE000000001"),
        share(2, "B", "INE000000002"),
        share(3, "C", "INE000000003"),
        share(4, "D", "INE000000004"),
        share(5, "E", "INE000000005"),
        share(6, "F", "INE000000006"),
    ];
    let today = [
        share(1, "A", "INE000000001"),
        share(2, "BNEW", "INE000000002"),
        share(3, "C", "INE000000103"),
        share(44, "D", "INE000000004"),
        share(5, "Z", "INE000000105"),
        share(66, "F", "INE000000106"),
        share(7, "NEW", "INE000000007"),
    ];
    let f = compare_shares(&before, &today);
    let kind = |n: &str| f.names[n][0].kind;
    assert_eq!(kind("BNEW"), ChangeKind::Renamed);
    assert_eq!(kind("C"), ChangeKind::IsinChanged);
    assert_eq!(kind("D"), ChangeKind::ShareIdChanged);
    assert_eq!(kind("Z"), ChangeKind::IdReused);
    assert_eq!(kind("F"), ChangeKind::IsinChanged);
    assert!(!f.names.contains_key("A"));
    assert_eq!(f.first_seen, BTreeSet::from([7]));
}

/// A list without ISINs says nothing about ISINs: no share may read as
/// changed (and lose its change % on the page) because a column was empty.
#[test]
fn test_compare_shares_a_missing_isin_is_not_a_changed_one() {
    let full = [share(1, "A", "INE000000001"), share(2, "B", "INE000000002")];
    let bare = [share(1, "A", ""), share(2, "B", "")];
    for (b, t) in [(&full, &bare), (&bare, &full), (&bare, &bare)] {
        assert!(compare_shares(b, t).names.is_empty());
    }
    let f = compare_shares(&full, &[share(1, "ANEW", ""), share(22, "B", "")]);
    assert_eq!(f.names["ANEW"][0].kind, ChangeKind::Renamed);
    assert_eq!(f.names["B"][0].kind, ChangeKind::ShareIdChanged);
}

#[test]
fn test_is_test_name_keeps_the_exchange_dummies_out() {
    assert!(is_test_name("011NSETEST") && !is_test_name("NTPC"));
    let rows = [row(1, "OPTSTK", "011NSETEST", NEAR, "CE", 1_000, 1)];
    let d = digest(&rows, TODAY);
    assert_eq!((d.contracts, d.unusable), (0, 0));
}

#[test]
fn test_normalise_one_spelling() {
    assert_eq!(normalise(" m&m "), "M&M");
}

/// The size of one trading day's file, read and compared.
#[test]
fn test_compare_a_whole_day_sized_file() {
    let day = |shift: i64| -> Vec<ContractRow> {
        (0..220_u64)
            .flat_map(move |n| {
                (0..3_u32).flat_map(move |e| {
                    let s: Vec<i64> = (0..100).map(|k| 100_000 + k * 1_000 + shift).collect();
                    let id = 1_000_000 + n * 1_000 + u64::from(e) * 300;
                    stock(&format!("S{n}"), id, NEAR + e * 100, &s, 500)
                })
            })
            .collect()
    };
    let same = run(&day(0), &day(0));
    assert!(same.names.is_empty());
    assert_eq!(same.names_compared, 220);
    assert_eq!(run(&day(0), &day(-450)).names.len(), 220);
}

proptest! {
    /// Any split or bonus ratio is seen, with kept ids or new ones, and the
    /// same file against itself never is.
    #[test]
    fn proptest_compare_sees_every_ratio(
        num in 2_i64..=10,
        den in 1_i64..=5,
        start in 200_i64..2_000,
        step in 1_i64..=5,
        keep_ids in any::<bool>(),
    ) {
        prop_assume!(num > den && num * 10 >= den * 12);
        // Strikes on a grid the ratio divides, a lot it divides too.
        let old: Vec<i64> = (0..20).map(|k| (start + k * step * 5) * 100 * num).collect();
        let new: Vec<i64> = old.iter().map(|s| s / num * den).collect();
        let lot = u32::try_from(den * 100).expect("lot");
        let new_lot = u32::try_from(num * 100).expect("lot");
        let before = stock("X", 100, NEAR, &old, lot);
        prop_assert!(run(&before, &before).names.is_empty());
        let today = stock("X", if keep_ids { 100 } else { 700 }, NEAR, &new, new_lot);
        let f = run(&before, &today);
        prop_assert!(!f.names.is_empty());
        prop_assert!(f.names["X"].iter().any(|c| c.kind.rescales_price()), "{:?}", f);
    }

    /// New strikes, in any number, are never a change; and whatever the rows,
    /// the compare answers without panicking.
    #[test]
    fn proptest_compare_added_strikes_are_never_a_change(
        extra in proptest::collection::vec(1_i64..5_000, 0..60),
    ) {
        let before = stock("X", 100, NEAR, &ladder(), 1_000);
        let mut today = before.clone();
        for (id, s) in (10_000_u64..).zip(extra.iter().collect::<BTreeSet<_>>()) {
            today.push(row(id, "OPTSTK", "X", NEAR, "CE", 200_000 + s * 100, 1_000));
        }
        prop_assert!(run(&before, &today).names.is_empty());
    }

    #[test]
    fn proptest_compare_never_panics_on_odd_rows(
        a in proptest::collection::vec((0_u64..20, 0_u32..3, -3_i64..8, 0_u32..3, any::<bool>()), 0..40),
        b in proptest::collection::vec((0_u64..20, 0_u32..3, -3_i64..8, 0_u32..3, any::<bool>()), 0..40),
    ) {
        let rows = |v: &[(u64, u32, i64, u32, bool)]| -> Vec<ContractRow> {
            v.iter()
                .map(|&(id, e, s, lot, call)| {
                    let strike = if s == 7 { i64::MAX } else { s * 100 };
                    let name = if id % 2 == 0 { "X" } else { "Y" };
                    row(id, "OPTSTK", name, NEAR + e, if call { "CE" } else { "PE" }, strike, lot)
                })
                .collect()
        };
        let _ = run(&rows(&a), &rows(&b));
    }
}
