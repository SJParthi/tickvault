//! Wave 50 storage audit & winter post-midnight boundary integration tests:
//!
//! 1. Verifies that ALL remaining QuestDB DDL ensure paths fail closed on an
//!    HTTP 200 `{"error":"table suspended"}` JSON envelope and leave gated
//!    tables unkeyed (`EnsuredTables`, `xverify_tables_keyed`).
//! 2. Verifies the public `daily_export::export_window_open_at` and
//!    `daily_export::arrival_open_from` winter post-midnight invariants across
//!    weekdays, Saturday, and the Dec 31 -> Jan 1 year rollover.

use chrono::NaiveDate;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

use tickvault_common::config::QuestDbConfig;
use tickvault_storage::cas_session_audit_persistence::ensure_cas_session_audit_table;
use tickvault_storage::day_repair_audit_persistence::ensure_day_repair_audit_table;
use tickvault_storage::dhan_live_crossverify_persistence::{
    ensure_dhan_live_crossverify_tables, xverify_tables_keyed,
};
use tickvault_storage::feed_aux_persistence::ensure_feed_aux_table;
use tickvault_storage::feed_gap_audit_persistence::ensure_feed_gap_audit_table;
use tickvault_storage::ilp_table_gate::{EnsuredTables, GatedTable};
use tickvault_storage::live_order_events_persistence::ensure_live_order_events_table;
use tickvault_storage::market_halt_events_persistence::ensure_market_halt_events_table;
use tickvault_storage::option_greeks_persistence::ensure_option_greeks_table;
use tickvault_storage::option_pcr_persistence::ensure_option_pcr_1m_table;
use tickvault_storage::order_audit_persistence::ensure_order_audit_table;
use tickvault_storage::order_leg_pnl_persistence::ensure_order_leg_pnl_table;
use tickvault_storage::order_update_events_persistence::ensure_order_update_events_table;
use tickvault_storage::partition_archive::daily_export::{
    ARRIVAL_SETTLE_SECS, arrival_open_from, export_window_open_at,
};
use tickvault_storage::pnl_audit_persistence::ensure_pnl_audit_table;
use tickvault_storage::position_update_events_persistence::ensure_position_update_events_table;
use tickvault_storage::premarket_checks_persistence::ensure_premarket_checks_table;
use tickvault_storage::shadow_persistence::ensure_shadow_candle_tables;
use tickvault_storage::token_event_audit_persistence::ensure_token_event_audit_table;
use tickvault_storage::ws_event_audit_persistence::ensure_ws_event_audit_table;

const HTTP_200_SUSPENDED_BODY: &str = r#"{"error":"table suspended"}"#;

async fn spawn_http_200_error_envelope_stub() -> QuestDbConfig {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback QuestDB stub");
    let port = listener.local_addr().expect("local_addr").port();
    tokio::spawn(async move {
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            HTTP_200_SUSPENDED_BODY.len(),
            HTTP_200_SUSPENDED_BODY
        );
        let reply_bytes = reply.into_bytes();
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let reply_bytes = reply_bytes.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let mut total = Vec::new();
                loop {
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    total.extend_from_slice(&buf[..n]);
                    if total.windows(4).any(|w| w == b"\r\n\r\n") || total.len() >= 16_384 {
                        break;
                    }
                }
                let _ = stream.write_all(&reply_bytes).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    QuestDbConfig {
        host: "127.0.0.1".to_string(),
        http_port: port,
        pg_port: 8812,
        ilp_port: 9009,
    }
}

#[tokio::test]
async fn test_wave50_all_remaining_ddl_ensures_fail_closed_on_http_200_error_envelope() {
    let qdb = spawn_http_200_error_envelope_stub().await;

    // 1. Primary hot/shadow DDL ensures fail closed and leave gated tables unkeyed.
    assert!(
        !ensure_feed_aux_table(&qdb).await,
        "ensure_feed_aux_table must fail closed on HTTP 200 error envelope"
    );
    assert!(
        !EnsuredTables::current().contains(GatedTable::FeedAuxPackets),
        "FeedAuxPackets must remain unkeyed after HTTP 200 error envelope"
    );

    assert!(
        !ensure_shadow_candle_tables(&qdb).await,
        "ensure_shadow_candle_tables must fail closed on HTTP 200 error envelope"
    );

    // 2. All 10 AuditSpillTable DDL ensures fail closed on HTTP 200 error envelope.
    assert!(
        !ensure_ws_event_audit_table(&qdb).await,
        "ensure_ws_event_audit_table must fail closed on HTTP 200 error envelope"
    );
    assert!(
        !ensure_token_event_audit_table(&qdb).await,
        "ensure_token_event_audit_table must fail closed on HTTP 200 error envelope"
    );
    assert!(
        !ensure_order_audit_table(&qdb).await,
        "ensure_order_audit_table must fail closed on HTTP 200 error envelope"
    );
    assert!(
        !ensure_pnl_audit_table(&qdb).await,
        "ensure_pnl_audit_table must fail closed on HTTP 200 error envelope"
    );
    assert!(
        !ensure_order_leg_pnl_table(&qdb).await,
        "ensure_order_leg_pnl_table must fail closed on HTTP 200 error envelope"
    );
    assert!(
        !ensure_order_update_events_table(&qdb).await,
        "ensure_order_update_events_table must fail closed on HTTP 200 error envelope"
    );
    assert!(
        !ensure_position_update_events_table(&qdb).await,
        "ensure_position_update_events_table must fail closed on HTTP 200 error envelope"
    );
    assert!(
        !ensure_live_order_events_table(&qdb).await,
        "ensure_live_order_events_table must fail closed on HTTP 200 error envelope"
    );
    assert!(
        !ensure_cas_session_audit_table(&qdb).await,
        "ensure_cas_session_audit_table must fail closed on HTTP 200 error envelope"
    );
    assert!(
        !ensure_feed_gap_audit_table(&qdb).await,
        "ensure_feed_gap_audit_table must fail closed on HTTP 200 error envelope"
    );

    // 3. Secondary DDL ensures fail closed and leave cross-verify tables unkeyed.
    assert!(
        ensure_option_greeks_table(&qdb).await.is_err(),
        "ensure_option_greeks_table must fail closed on HTTP 200 error envelope"
    );
    assert!(
        ensure_option_pcr_1m_table(&qdb).await.is_err(),
        "ensure_option_pcr_1m_table must fail closed on HTTP 200 error envelope"
    );
    assert!(
        !ensure_market_halt_events_table(&qdb).await,
        "ensure_market_halt_events_table must fail closed on HTTP 200 error envelope"
    );
    assert!(
        !ensure_dhan_live_crossverify_tables(&qdb).await,
        "ensure_dhan_live_crossverify_tables must fail closed on HTTP 200 error envelope"
    );
    assert!(
        !xverify_tables_keyed(),
        "cross-verify tables must remain unkeyed after HTTP 200 error envelope"
    );
    assert!(
        ensure_premarket_checks_table(&qdb).await.is_err(),
        "ensure_premarket_checks_table must fail closed on HTTP 200 error envelope"
    );
    assert!(
        !ensure_day_repair_audit_table(&qdb).await,
        "ensure_day_repair_audit_table must fail closed on HTTP 200 error envelope"
    );

    // 4. Selective DDL failure for `ensure_dhan_live_crossverify_tables` (run
    //    sequentially here after `!xverify_tables_keyed()` above so the
    //    process-wide `XVERIFY_TABLES_KEYED` flag cannot race across tests):
    //    - failing ONLY a `DEDUP ENABLE` statement returns `false` and leaves
    //      `xverify_tables_keyed()` false;
    //    - failing ONLY an `ADD COLUMN` statement returns `true` and sets
    //      `xverify_tables_keyed()` true.
    async fn spawn_selective_questdb_stub(fail_pred: fn(&str) -> bool) -> QuestDbConfig {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind selective QuestDB stub");
        let port = listener.local_addr().expect("local_addr").port();
        tokio::spawn(async move {
            let ok_body = r#"{"ddl":"OK"}"#;
            let ok_reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ok_body}",
                ok_body.len()
            )
            .into_bytes();
            let err_reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{HTTP_200_SUSPENDED_BODY}",
                HTTP_200_SUSPENDED_BODY.len()
            )
            .into_bytes();
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let ok_reply = ok_reply.clone();
                let err_reply = err_reply.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let mut total = Vec::new();
                    loop {
                        let Ok(n) = stream.read(&mut buf).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        total.extend_from_slice(&buf[..n]);
                        if total.windows(4).any(|w| w == b"\r\n\r\n") || total.len() >= 16_384 {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&total);
                    let first_line = req.lines().next().unwrap_or("");
                    let reply = if fail_pred(first_line) {
                        &err_reply
                    } else {
                        &ok_reply
                    };
                    let _ = stream.write_all(reply).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: port,
            pg_port: 8812,
            ilp_port: 9009,
        }
    }

    let qdb_fail_dedup =
        spawn_selective_questdb_stub(|line| line.contains("DEDUP") && line.contains("ENABLE"))
            .await;
    assert!(
        !ensure_dhan_live_crossverify_tables(&qdb_fail_dedup).await,
        "failing ONLY a DEDUP ENABLE statement must make ensure_dhan_live_crossverify_tables return false"
    );
    assert!(
        !xverify_tables_keyed(),
        "DEDUP ENABLE-only failure must keep xverify_tables_keyed() false"
    );

    let qdb_fail_add_col =
        spawn_selective_questdb_stub(|line| line.contains("ADD") && line.contains("COLUMN")).await;
    assert!(
        ensure_dhan_live_crossverify_tables(&qdb_fail_add_col).await,
        "failing ONLY an ADD COLUMN statement must still let ensure_dhan_live_crossverify_tables return true"
    );
    assert!(
        xverify_tables_keyed(),
        "ADD COLUMN-only failure must still mark xverify_tables_keyed() true"
    );
}

#[test]
fn test_wave50_public_winter_export_window_and_t23_settle_grace() {
    let mk = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).expect("valid date");
    let winter_tue = mk(2026, 12, 15);
    let winter_sat = mk(2026, 12, 19);
    let dec31 = mk(2026, 12, 31);
    let jan1 = mk(2027, 1, 1);

    assert!(!export_window_open_at(winter_tue, 30));
    assert!(export_window_open_at(winter_tue, 60));
    assert!(!export_window_open_at(winter_sat, 30));
    assert!(export_window_open_at(winter_sat, 60));
    assert!(!export_window_open_at(jan1, 30));
    assert!(export_window_open_at(jan1, 60));

    assert_eq!(
        arrival_open_from(dec31, jan1, 0),
        dec31.and_hms_opt(23, 0, 0)
    );
    assert_eq!(
        arrival_open_from(dec31, jan1, ARRIVAL_SETTLE_SECS - 1),
        dec31.and_hms_opt(23, 0, 0)
    );
    assert_eq!(arrival_open_from(dec31, jan1, ARRIVAL_SETTLE_SECS), None);
}
