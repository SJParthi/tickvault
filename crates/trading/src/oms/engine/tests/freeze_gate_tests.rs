//! Tests of `engine/freeze_gate.rs`: the one-order check, the paper cut and
//! the per-piece order charge. A child of `engine.rs`'s `mod tests`, so its
//! helpers are in scope; the body sits in a `#[cfg(test)]` block for the
//! exit-order seam guard, like its siblings.

#[cfg(test)]
mod cases {
    use super::super::*;
    use crate::oms::freeze::{ContractRef, FreezeBook, FreezeRow, FreezeTable};

    const SID: u64 = 52_432;

    fn day() -> chrono::NaiveDate {
        chrono::NaiveDate::from_ymd_opt(2026, 1, 6).expect("test date")
    }

    /// A book giving [`SID`] (`NSE_FNO`) a freeze limit of `units`.
    fn book(units: i64) -> Arc<FreezeBook> {
        let table = FreezeTable::from_rows([FreezeRow {
            segment: ExchangeSegment::NseFno,
            symbol: "NIFTY".to_owned(),
            effective_from: day(),
            units,
        }]);
        let contract = ContractRef {
            security_id: SID,
            segment: ExchangeSegment::NseFno,
            symbol: "NIFTY",
            lot_size: 25,
        };
        Arc::new(FreezeBook::build(&table, day(), [contract]).0)
    }

    fn request(quantity: i64) -> PlaceOrderRequest {
        let mut r = make_place_request();
        r.quantity = quantity;
        r
    }

    /// Lot 25 at a limit of 110: one order carries 100.
    #[tokio::test]
    async fn test_set_freeze_book_makes_place_order_refuse_above_the_limit() {
        let mut oms = make_dry_oms();
        assert!(oms.freeze_book().is_none());
        assert!(!oms.needs_pieces(&request(1_000)), "off: nothing is cut");
        oms.place_order(request(1_000)).await.expect("off");
        oms.set_freeze_book(book(110));
        assert_eq!(oms.freeze_book().map(|b| b.day()), Some(day()));
        let used = oms.order_budget.used_today();
        assert!(oms.needs_pieces(&request(125)));
        let err = oms.place_order(request(125)).await.expect_err("125 > 100");
        assert!(matches!(err, OmsError::RiskRejected { .. }), "{err:?}");
        assert_eq!(oms.order_budget.used_today(), used, "nothing was counted");
        assert!(!oms.needs_pieces(&request(100)));
        oms.place_order(request(100)).await.expect("fits");
        // Another instrument with the same id is another key: no limit known,
        // so it is not stopped here.
        let mut other = request(1_000);
        other.exchange_segment = ExchangeSegment::BseFno;
        oms.place_order(other).await.expect("unknown passes");
    }

    /// A single lot is never refused, even above the limit.
    #[tokio::test]
    async fn test_needs_pieces_one_lot_above_the_limit_still_goes_out() {
        let mut oms = make_dry_oms();
        oms.set_freeze_book(book(10));
        assert!(!oms.needs_pieces(&request(25)));
        oms.place_order(request(25)).await.expect("one lot");
        let ids = oms.place_paper_in_pieces(&request(75)).expect("cut");
        assert_eq!(ids.len(), 3);
    }

    #[tokio::test]
    async fn test_modify_order_refuses_only_a_raise_above_the_limit() {
        let mut oms = make_dry_oms();
        let id = oms
            .place_order(request(200))
            .await
            .expect("before the limit");
        oms.set_freeze_book(book(110));
        let modify = |quantity| ModifyOrderRequest {
            order_type: OrderType::Limit,
            quantity,
            price: 101.0,
            trigger_price: 0.0,
            validity: OrderValidity::Day,
            disclosed_quantity: 0,
        };
        assert!(matches!(
            oms.modify_order(&id, modify(225)).await,
            Err(OmsError::RiskRejected { .. })
        ));
        oms.modify_order(&id, modify(200)).await.expect("unchanged");
        oms.modify_order(&id, modify(150)).await.expect("cut down");
        oms.modify_order(&id, modify(50)).await.expect("small");
        oms.modify_order(&id, modify(100)).await.expect("within");
        assert_eq!(oms.order(&id).map(|o| o.quantity), Some(100));
    }

    #[test]
    fn test_place_paper_in_pieces_and_order_budget_left_count_to_the_limit() {
        let mut oms = make_dry_oms();
        assert!(
            oms.place_paper_in_pieces(&request(250)).is_err(),
            "no limit known"
        );
        oms.set_freeze_book(book(110));
        let left = oms.order_budget_left();
        let ids = oms.place_paper_in_pieces(&request(250)).expect("cut");
        let quantities: Vec<i64> = ids
            .iter()
            .filter_map(|id| oms.order(id).map(|o| o.quantity))
            .collect();
        assert_eq!(quantities, vec![100, 100, 50]);
        assert_eq!(oms.order_budget_left(), left - 3);
        assert_eq!(oms.total_placed(), 3);
        // Per second: 3 more fit in 10, then 3 more, then none; a refusal
        // places and counts nothing.
        oms.place_paper_in_pieces(&request(250)).expect("6 of 10");
        oms.place_paper_in_pieces(&request(250)).expect("9 of 10");
        assert!(matches!(
            oms.place_paper_in_pieces(&request(250)),
            Err(OmsError::RateLimited)
        ));
        assert_eq!(oms.total_placed(), 9);
        assert_eq!(oms.order_budget_left(), left - 9);
    }

    /// The cut never reaches a live OMS.
    #[test]
    fn test_place_paper_in_pieces_refuses_a_live_oms() {
        let mut oms = make_dry_oms();
        oms.set_freeze_book(book(110));
        oms.enable_live_mode();
        assert!(matches!(
            oms.place_paper_in_pieces(&request(250)),
            Err(OmsError::RiskRejected { .. })
        ));
        assert_eq!(oms.total_placed(), 0);
    }

    /// The day's own limit wins over a looser caller's, never a tighter one.
    #[tokio::test]
    async fn test_place_order_sliced_uses_the_smaller_limit() {
        let mut oms = make_dry_oms();
        oms.set_freeze_book(book(110));
        let ids = oms.place_order_sliced(request(200), 1_000).await;
        assert_eq!(ids.expect("cut").len(), 2);
        let ids = oms.place_order_sliced(request(100), 50).await;
        assert_eq!(ids.expect("cut").len(), 2);
    }
}
