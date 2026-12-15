//! Sync `#[test]` financial boundary tests for all 22 `OrderApiClient` async methods.
//!
//! Kept in a sibling file so `oms/api_client.rs` stays well below the 10,000-line
//! `source_size_ratchet_guard` ceiling, and structured with literal `#[test]`
//! attributes directly above each `fn test_<method>_boundary_*` so
//! `financial-test-guard.sh` verifies boundary coverage across every endpoint.

use std::time::Duration;

use reqwest::Client;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;

fn block_on_test<F: core::future::Future<Output = ()>>(fut: F) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("single-threaded test runtime");
    rt.block_on(fut);
}

async fn start_boundary_mock(status: u16, body: &str) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let base_url = format!("http://127.0.0.1:{}", addr.port());
    let body = body.to_owned();
    let handle = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut req_buf = Vec::with_capacity(1024);
            let mut chunk = [0u8; 1024];
            let header_end = loop {
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => break None,
                    Ok(n) => {
                        req_buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break Some(pos + 4);
                        }
                    }
                }
            };
            if let Some(body_start) = header_end {
                let headers_str = String::from_utf8_lossy(&req_buf[..body_start]);
                let content_len: usize = headers_str
                    .lines()
                    .find_map(|line| {
                        let (name, val) = line.split_once(':')?;
                        if name.trim().eq_ignore_ascii_case("content-length") {
                            val.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                let target_len = body_start.saturating_add(content_len);
                while req_buf.len() < target_len {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req_buf.extend_from_slice(&chunk[..n]),
                    }
                }
            }
            let response = format!(
                "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.flush().await;
            let _ = stream.shutdown().await;
        }
    });
    (base_url, handle)
}

fn boundary_client(base_url: &str) -> OrderApiClient {
    let http = Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .expect("http client");
    OrderApiClient::new(http, base_url.to_owned(), "TEST-100".to_owned())
}

fn sample_place_req() -> DhanPlaceOrderRequest {
    DhanPlaceOrderRequest {
        dhan_client_id: "100".to_owned(),
        transaction_type: "BUY".to_owned(),
        exchange_segment: "NSE_FNO".to_owned(),
        product_type: "INTRADAY".to_owned(),
        order_type: "LIMIT".to_owned(),
        validity: "DAY".to_owned(),
        security_id: "52432".to_owned(),
        quantity: 0,
        price: 0.0,
        trigger_price: 0.0,
        disclosed_quantity: 0,
        after_market_order: false,
        correlation_id: "corr-boundary-1".to_owned(),
    }
}

fn sample_modify_req() -> DhanModifyOrderRequest {
    DhanModifyOrderRequest {
        dhan_client_id: "100".to_owned(),
        order_id: "ORD-1".to_owned(),
        order_type: "LIMIT".to_owned(),
        leg_name: String::new(),
        quantity: 0,
        price: 0.0,
        trigger_price: 0.0,
        validity: "DAY".to_owned(),
        disclosed_quantity: 0,
    }
}

#[test]
fn test_get_all_orders_boundary_empty_and_malformed() {
    block_on_test(async {
        let (url, h) = start_boundary_mock(200, "[]").await;
        let orders = boundary_client(&url).get_all_orders("jwt").await.unwrap();
        assert!(orders.is_empty());
        h.abort();

        let (url, h) = start_boundary_mock(200, "{broken").await;
        let err = boundary_client(&url)
            .get_all_orders("jwt")
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::JsonError(_)));
        h.abort();
    });
}

#[test]
fn test_get_positions_boundary_empty_and_http_error() {
    block_on_test(async {
        let (url, h) = start_boundary_mock(200, "[]").await;
        let positions = boundary_client(&url).get_positions("jwt").await.unwrap();
        assert!(positions.is_empty());
        h.abort();

        let (url, h) = start_boundary_mock(429, "{}").await;
        let err = boundary_client(&url)
            .get_positions("jwt")
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::DhanRateLimited));
        h.abort();
    });
}

#[test]
fn test_convert_position_boundary_zero_qty_and_error() {
    block_on_test(async {
        let req = DhanConvertPositionRequest {
            dhan_client_id: "100".to_owned(),
            from_product_type: "INTRADAY".to_owned(),
            to_product_type: "CNC".to_owned(),
            exchange_segment: "NSE_EQ".to_owned(),
            position_type: "LONG".to_owned(),
            security_id: "2885".to_owned(),
            convert_qty: "0".to_owned(),
            trading_symbol: "RELIANCE".to_owned(),
        };
        let (url, h) = start_boundary_mock(202, "").await;
        assert!(
            boundary_client(&url)
                .convert_position("jwt", &req)
                .await
                .is_ok()
        );
        h.abort();

        let (url, h) = start_boundary_mock(400, r#"{"errorCode":"DH-905"}"#).await;
        let err = boundary_client(&url)
            .convert_position("jwt", &req)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            OmsError::DhanApiError {
                status_code: 400,
                ..
            }
        ));
        h.abort();
    });
}

#[test]
fn test_exit_all_positions_boundary_rate_limit_and_malformed() {
    block_on_test(async {
        let (url, h) = start_boundary_mock(429, "{}").await;
        let err = boundary_client(&url)
            .exit_all_positions("jwt")
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::DhanRateLimited));
        h.abort();

        let (url, h) = start_boundary_mock(200, "not-json").await;
        let err = boundary_client(&url)
            .exit_all_positions("jwt")
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::JsonError(_)));
        h.abort();
    });
}

#[test]
fn test_calculate_margin_boundary_zero_price_and_error() {
    block_on_test(async {
        let req = MarginCalculatorRequest {
            dhan_client_id: "100".to_owned(),
            exchange_segment: "NSE_FNO".to_owned(),
            transaction_type: "BUY".to_owned(),
            quantity: 0,
            product_type: "INTRADAY".to_owned(),
            security_id: "52432".to_owned(),
            price: 0.0,
            trigger_price: 0.0,
        };
        let (url, h) = start_boundary_mock(
            200,
            r#"{"totalMargin":0.0,"spanMargin":0.0,"exposureMargin":0.0,"availableBalance":0.0,"insufficientBalance":0.0,"leverage":"1.0"}"#,
        )
        .await;
        let resp = boundary_client(&url)
            .calculate_margin("jwt", &req)
            .await
            .unwrap();
        assert_eq!(resp.total_margin, 0.0);
        h.abort();

        let (url, h) = start_boundary_mock(500, r#"{"errorCode":"DH-908"}"#).await;
        let err = boundary_client(&url)
            .calculate_margin("jwt", &req)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            OmsError::DhanApiError {
                status_code: 500,
                ..
            }
        ));
        h.abort();
    });
}

#[test]
fn test_calculate_multi_margin_boundary_empty_scrip_list_and_error() {
    block_on_test(async {
        let req = MultiMarginRequest {
            dhan_client_id: "TEST-100".to_owned(),
            include_position: false,
            include_order: false,
            scrip_list: vec![],
        };
        let (url, h) = start_boundary_mock(
            200,
            r#"{"total_margin":"0","span_margin":"0","exposure_margin":"0","equity_margin":"0","fo_margin":"0","commodity_margin":"0","currency":"0","hedge_benefit":"0"}"#,
        )
        .await;
        let resp = boundary_client(&url)
            .calculate_multi_margin("jwt", &req)
            .await
            .unwrap();
        assert_eq!(resp.total_margin, 0.0);
        h.abort();

        let (url, h) = start_boundary_mock(200, "invalid").await;
        let err = boundary_client(&url)
            .calculate_multi_margin("jwt", &req)
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::JsonError(_)));
        h.abort();
    });
}

#[test]
fn test_get_trade_history_boundary_zero_page_empty_and_error() {
    block_on_test(async {
        let (url, h) = start_boundary_mock(200, "[]").await;
        let rows = boundary_client(&url)
            .get_trade_history("jwt", "2026-01-01", "2026-01-01", 0)
            .await
            .unwrap();
        assert!(rows.is_empty());
        h.abort();

        let (url, h) = start_boundary_mock(400, r#"{"errorCode":"DH-905"}"#).await;
        let err = boundary_client(&url)
            .get_trade_history("jwt", "", "", u32::MAX)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            OmsError::DhanApiError {
                status_code: 400,
                ..
            }
        ));
        h.abort();
    });
}

#[test]
fn test_get_super_orders_boundary_empty_and_malformed() {
    block_on_test(async {
        let (url, h) = start_boundary_mock(200, "[]").await;
        let rows = boundary_client(&url).get_super_orders("jwt").await.unwrap();
        assert!(rows.is_empty());
        h.abort();

        let (url, h) = start_boundary_mock(200, "{bad-json").await;
        let err = boundary_client(&url)
            .get_super_orders("jwt")
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::JsonError(_)));
        h.abort();
    });
}

#[test]
fn test_create_forever_order_boundary_zero_qty_and_error() {
    block_on_test(async {
        let req = DhanForeverOrderRequest {
            dhan_client_id: "100".to_owned(),
            correlation_id: String::new(),
            order_flag: "SINGLE".to_owned(),
            transaction_type: "BUY".to_owned(),
            exchange_segment: "NSE_EQ".to_owned(),
            product_type: "CNC".to_owned(),
            order_type: "LIMIT".to_owned(),
            validity: "DAY".to_owned(),
            security_id: "1333".to_owned(),
            quantity: 0,
            disclosed_quantity: 0,
            price: 0.0,
            trigger_price: 0.0,
            price1: None,
            trigger_price1: None,
            quantity1: None,
        };
        let (url, h) = start_boundary_mock(400, r#"{"errorCode":"DH-905"}"#).await;
        let err = boundary_client(&url)
            .create_forever_order("jwt", &req)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            OmsError::DhanApiError {
                status_code: 400,
                ..
            }
        ));
        h.abort();

        let (url, h) = start_boundary_mock(200, "not-json").await;
        let err = boundary_client(&url)
            .create_forever_order("jwt", &req)
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::JsonError(_)));
        h.abort();
    });
}

#[test]
fn test_delete_forever_order_boundary_empty_id_and_error() {
    block_on_test(async {
        let (url, h) = start_boundary_mock(404, r#"{"errorCode":"DH-905"}"#).await;
        let err = boundary_client(&url)
            .delete_forever_order("jwt", "")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            OmsError::DhanApiError {
                status_code: 404,
                ..
            }
        ));
        h.abort();

        let (url, h) = start_boundary_mock(200, "not-json").await;
        let err = boundary_client(&url)
            .delete_forever_order("jwt", "FO-0")
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::JsonError(_)));
        h.abort();
    });
}

#[test]
fn test_get_all_forever_orders_boundary_empty_and_malformed() {
    block_on_test(async {
        let (url, h) = start_boundary_mock(200, "[]").await;
        let rows = boundary_client(&url)
            .get_all_forever_orders("jwt")
            .await
            .unwrap();
        assert!(rows.is_empty());
        h.abort();

        let (url, h) = start_boundary_mock(500, r#"{"errorCode":"DH-908"}"#).await;
        let err = boundary_client(&url)
            .get_all_forever_orders("jwt")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            OmsError::DhanApiError {
                status_code: 500,
                ..
            }
        ));
        h.abort();
    });
}

#[test]
fn test_place_order_slicing_boundary_empty_array_and_error() {
    block_on_test(async {
        let req = sample_place_req();
        let (url, h) = start_boundary_mock(200, "[]").await;
        let resp = boundary_client(&url)
            .place_order_slicing("jwt", &req)
            .await
            .unwrap();
        assert!(matches!(resp, SlicingResponse::Many(v) if v.is_empty()));
        h.abort();

        let (url, h) = start_boundary_mock(429, "{}").await;
        let err = boundary_client(&url)
            .place_order_slicing("jwt", &req)
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::DhanRateLimited));
        h.abort();
    });
}

#[test]
fn test_get_order_by_correlation_id_boundary_empty_and_error() {
    block_on_test(async {
        let (url, h) = start_boundary_mock(404, r#"{"errorCode":"DH-905"}"#).await;
        let err = boundary_client(&url)
            .get_order_by_correlation_id("jwt", "")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            OmsError::DhanApiError {
                status_code: 404,
                ..
            }
        ));
        h.abort();

        let (url, h) = start_boundary_mock(200, "not-json").await;
        let err = boundary_client(&url)
            .get_order_by_correlation_id("jwt", "corr-1")
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::JsonError(_)));
        h.abort();
    });
}

#[test]
fn test_get_trades_boundary_empty_and_malformed() {
    block_on_test(async {
        let (url, h) = start_boundary_mock(200, "[]").await;
        let trades = boundary_client(&url).get_trades("jwt").await.unwrap();
        assert!(trades.is_empty());
        h.abort();

        let (url, h) = start_boundary_mock(200, "{").await;
        let err = boundary_client(&url).get_trades("jwt").await.unwrap_err();
        assert!(matches!(err, OmsError::JsonError(_)));
        h.abort();
    });
}

#[test]
fn test_get_trades_for_order_boundary_empty_and_error() {
    block_on_test(async {
        let (url, h) = start_boundary_mock(200, "[]").await;
        let trades = boundary_client(&url)
            .get_trades_for_order("jwt", "")
            .await
            .unwrap();
        assert!(trades.is_empty());
        h.abort();

        let (url, h) = start_boundary_mock(500, r#"{"errorCode":"DH-908"}"#).await;
        let err = boundary_client(&url)
            .get_trades_for_order("jwt", "ORD-0")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            OmsError::DhanApiError {
                status_code: 500,
                ..
            }
        ));
        h.abort();
    });
}

#[test]
fn test_configure_pnl_exit_boundary_zero_values_and_error() {
    block_on_test(async {
        let req = PnlExitRequest {
            profit_value: "0.00".to_owned(),
            loss_value: "0.00".to_owned(),
            product_type: vec![],
            enable_kill_switch: false,
        };
        let (url, h) = start_boundary_mock(400, r#"{"errorCode":"DH-905"}"#).await;
        let err = boundary_client(&url)
            .configure_pnl_exit("jwt", &req)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            OmsError::DhanApiError {
                status_code: 400,
                ..
            }
        ));
        h.abort();

        let (url, h) = start_boundary_mock(200, "{").await;
        let err = boundary_client(&url)
            .configure_pnl_exit("jwt", &req)
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::JsonError(_)));
        h.abort();
    });
}

#[test]
fn test_stop_pnl_exit_boundary_error_and_malformed() {
    block_on_test(async {
        let (url, h) = start_boundary_mock(429, "{}").await;
        let err = boundary_client(&url)
            .stop_pnl_exit("jwt")
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::DhanRateLimited));
        h.abort();

        let (url, h) = start_boundary_mock(200, "not-json").await;
        let err = boundary_client(&url)
            .stop_pnl_exit("jwt")
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::JsonError(_)));
        h.abort();
    });
}

#[test]
fn test_get_pnl_exit_status_boundary_malformed_and_error() {
    block_on_test(async {
        let (url, h) = start_boundary_mock(200, "not-json").await;
        let err = boundary_client(&url)
            .get_pnl_exit_status("jwt")
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::JsonError(_)));
        h.abort();

        let (url, h) = start_boundary_mock(503, r#"{"errorCode":"DH-908"}"#).await;
        let err = boundary_client(&url)
            .get_pnl_exit_status("jwt")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            OmsError::DhanApiError {
                status_code: 503,
                ..
            }
        ));
        h.abort();
    });
}

#[test]
fn test_run_order_ladder_boundary_cooldown_and_non_retryable() {
    block_on_test(async {
        let client = boundary_client("http://127.0.0.1:1");
        // Non-retryable DH-905 fails on attempt 1 without looping.
        let mut calls = 0u32;
        let err = client
            .run_order_ladder(OrderEndpoint::Place, "boundary_op", || {
                calls += 1;
                async {
                    Err::<(), OmsError>(OmsError::DhanApiError {
                        status_code: 400,
                        message: r#"{"errorCode":"DH-905","errorMessage":"bad input"}"#.to_owned(),
                    })
                }
            })
            .await
            .unwrap_err();
        assert_eq!(calls, 1);
        assert!(matches!(
            err,
            OmsError::DhanApiError {
                status_code: 400,
                ..
            }
        ));

        // Engaged STOP-ALL latch refuses before invoking closure (0 calls).
        client
            .cooldown
            .engage(constants::DATA_805_STOP_ALL_COOLDOWN_SECS);
        let mut latch_calls = 0u32;
        let err = client
            .run_order_ladder(OrderEndpoint::Place, "boundary_op", || {
                latch_calls += 1;
                async { Ok::<(), OmsError>(()) }
            })
            .await
            .unwrap_err();
        assert_eq!(latch_calls, 0);
        assert!(matches!(err, OmsError::StopAllCooldown { .. }));
    });
}

#[test]
fn test_place_order_with_policy_boundary_cooldown_and_error() {
    block_on_test(async {
        let req = sample_place_req();
        let (url, h) = start_boundary_mock(400, r#"{"errorCode":"DH-905"}"#).await;
        let client = boundary_client(&url);
        let err = client
            .place_order_with_policy("jwt", &req)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            OmsError::DhanApiError {
                status_code: 400,
                ..
            }
        ));
        h.abort();

        client
            .cooldown
            .engage(constants::DATA_805_STOP_ALL_COOLDOWN_SECS);
        let err = client
            .place_order_with_policy("jwt", &req)
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::StopAllCooldown { .. }));
    });
}

#[test]
fn test_modify_order_with_policy_boundary_cooldown_and_error() {
    block_on_test(async {
        let req = sample_modify_req();
        let (url, h) = start_boundary_mock(400, r#"{"errorCode":"DH-905"}"#).await;
        let client = boundary_client(&url);
        let err = client
            .modify_order_with_policy("jwt", "ORD-1", &req)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            OmsError::DhanApiError {
                status_code: 400,
                ..
            }
        ));
        h.abort();

        client
            .cooldown
            .engage(constants::DATA_805_STOP_ALL_COOLDOWN_SECS);
        let err = client
            .modify_order_with_policy("jwt", "ORD-1", &req)
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::StopAllCooldown { .. }));
    });
}

#[test]
fn test_cancel_order_with_policy_boundary_cooldown_and_error() {
    block_on_test(async {
        let (url, h) = start_boundary_mock(400, r#"{"errorCode":"DH-905"}"#).await;
        let client = boundary_client(&url);
        let err = client
            .cancel_order_with_policy("jwt", "ORD-1")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            OmsError::DhanApiError {
                status_code: 400,
                ..
            }
        ));
        h.abort();

        client
            .cooldown
            .engage(constants::DATA_805_STOP_ALL_COOLDOWN_SECS);
        let err = client
            .cancel_order_with_policy("jwt", "ORD-1")
            .await
            .unwrap_err();
        assert!(matches!(err, OmsError::StopAllCooldown { .. }));
    });
}
