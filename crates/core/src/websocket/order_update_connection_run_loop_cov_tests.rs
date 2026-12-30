//! Coverage tests for the order-update WebSocket reconnect loop
//! (`run_order_update_connection`), its post-close sleep, the outage page,
//! the audit-row emitter and the pre-dial half of `connect_and_listen`.
//!
//! Every test asserts an outcome: the `ws_event_audit` rows the loop emits
//! (kind, source, reason, attempts, down_secs), counters observed through a
//! thread-local metrics recorder, the login frame a local 127.0.0.1 server
//! receives, or the returned error variant. Time is paused (tokio test-util),
//! so backoff, post-close sleep and the stability window run in virtual time.
//!
//! The market-hours branch of the loop reads the wall clock through
//! `is_within_market_hours(&calendar)`. Tests pin it OFF deterministically by
//! listing today (IST) as a holiday; the one in-market test asserts whichever
//! branch the wall clock actually selects.

#[cfg(test)]
mod tests {
    use super::super::*;

    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    use arc_swap::ArcSwap;
    use chrono::{Datelike, Weekday};
    use secrecy::SecretString;
    use tickvault_common::config::{NseHolidayEntry, TradingConfig};
    use tickvault_common::ws_event_types::{WsEventAuditRow, WsEventKind};
    use tokio::sync::mpsc;

    use crate::auth::types::TokenState;
    use crate::notification::NotificationService;

    /// Serialises the tests in this file: they share the process-wide token
    /// manager (read by the post-close sleep) and, in one test, the market-hours
    /// override.
    static RUN_LOOP_TEST_LOCK: Mutex<()> = Mutex::new(());

    const TEST_CLIENT_ID: &str = "1000000001";
    const NO_TOKEN_REASON: &str = "no authentication token available";

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        RUN_LOOP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    // ---------------------------------------------------------------------------
    // Metrics recorder (thread-local, via `metrics::with_local_recorder`)
    // ---------------------------------------------------------------------------

    type CounterMap = Arc<Mutex<BTreeMap<String, u64>>>;

    #[derive(Default)]
    struct CountingRecorder {
        counters: CounterMap,
    }

    struct CountingCounter {
        key: String,
        counters: CounterMap,
    }

    impl metrics::CounterFn for CountingCounter {
        fn increment(&self, value: u64) {
            if let Ok(mut map) = self.counters.lock() {
                let slot = map.entry(self.key.clone()).or_insert(0);
                *slot = slot.saturating_add(value);
            }
        }
        fn absolute(&self, value: u64) {
            if let Ok(mut map) = self.counters.lock() {
                map.insert(self.key.clone(), value);
            }
        }
    }

    impl metrics::Recorder for CountingRecorder {
        fn describe_counter(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_gauge(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_histogram(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn register_counter(
            &self,
            key: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Counter {
            let mut labels: Vec<String> = key
                .labels()
                .map(|l| format!("{}={}", l.key(), l.value()))
                .collect();
            labels.sort();
            let rendered = if labels.is_empty() {
                key.name().to_string()
            } else {
                format!("{}{{{}}}", key.name(), labels.join(","))
            };
            metrics::Counter::from_arc(Arc::new(CountingCounter {
                key: rendered,
                counters: Arc::clone(&self.counters),
            }))
        }
        fn register_gauge(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
            metrics::Gauge::noop()
        }
        fn register_histogram(
            &self,
            _: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Histogram {
            metrics::Histogram::noop()
        }
    }

    impl CountingRecorder {
        fn get(&self, key: &str) -> u64 {
            self.counters
                .lock()
                .map(|m| m.get(key).copied().unwrap_or(0))
                .unwrap_or(0)
        }
    }

    /// Runs `make()`'s future on a paused current-thread runtime with `recorder`
    /// installed on this thread. Every task of a current-thread runtime is polled
    /// on this thread, so spawned tasks record into `recorder` too.
    fn run_paused<T, F>(recorder: &CountingRecorder, make: impl FnOnce() -> F) -> T
    where
        F: std::future::Future<Output = T>,
    {
        metrics::with_local_recorder(recorder, || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .expect("paused runtime builds");
            rt.block_on(make())
        })
    }

    // ---------------------------------------------------------------------------
    // Fixtures
    // ---------------------------------------------------------------------------

    fn today_ist() -> chrono::NaiveDate {
        Utc::now().with_timezone(&ist_offset()).date_naive()
    }

    /// A calendar with no holidays, or with today (IST) listed as a holiday so
    /// `is_within_market_hours` is false whatever the wall clock reads. A weekend
    /// is already a non-trading day (and the calendar refuses weekend holidays).
    fn calendar(holiday_today: bool) -> TradingCalendar {
        let today = today_ist();
        let tomorrow = today + chrono::Duration::days(1);
        let mut holidays = Vec::new();
        if holiday_today {
            for day in [today, tomorrow] {
                if !matches!(day.weekday(), Weekday::Sat | Weekday::Sun) {
                    holidays.push(NseHolidayEntry {
                        date: day.format("%Y-%m-%d").to_string(),
                        name: "Test holiday".to_string(),
                    });
                }
            }
        }
        let cfg = TradingConfig {
            market_open_time: "09:00:00".to_string(),
            market_close_time: "15:30:00".to_string(),
            order_cutoff_time: "15:29:00".to_string(),
            data_collection_start: "09:00:00".to_string(),
            data_collection_end: "15:30:00".to_string(),
            timezone: "Asia/Kolkata".to_string(),
            max_orders_per_second: 10,
            nse_holidays: holidays,
            muhurat_trading_dates: vec![],
            nse_mock_trading_dates: vec![],
        };
        TradingCalendar::from_config(&cfg).expect("test calendar builds")
    }

    fn off_hours_calendar() -> Arc<TradingCalendar> {
        let cal = calendar(true);
        assert!(
            !is_within_market_hours(&cal),
            "precondition: today is a holiday or weekend, so the loop runs off-hours"
        );
        Arc::new(cal)
    }

    fn token_state(valid_for_secs: i64) -> TokenState {
        let now = Utc::now().with_timezone(&ist_offset());
        TokenState::from_cached(
            SecretString::from("eyJ.test-order-update.token".to_string()),
            now + chrono::Duration::seconds(valid_for_secs),
            now - chrono::Duration::hours(1),
        )
    }

    fn token_handle(state: Option<TokenState>) -> TokenHandle {
        Arc::new(ArcSwap::new(Arc::new(state)))
    }

    /// The post-close sleep consults the process-wide token manager. Make sure it
    /// holds a token valid for a day, so `force_renewal_if_stale` takes its
    /// fresh-token arm and never reaches the network. The only other reader of
    /// the global manager is an idempotency test that does not read its token.
    fn install_fresh_global_token_manager() {
        let _ = crate::auth::token_manager::set_global_token_manager(
            crate::auth::token_manager::TokenManager::new_for_test(Some(token_state(86_400))),
        );
        let tm = crate::auth::token_manager::global_token_manager()
            .expect("global token manager installed");
        tm.token_handle().store(Arc::new(Some(token_state(86_400))));
    }

    fn install_crypto_provider() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    }

    async fn recv_rows(rx: &mut mpsc::Receiver<WsEventAuditRow>, n: usize) -> Vec<WsEventAuditRow> {
        // Every caller runs on paused Tokio time. Multiple retry episodes can
        // sleep across a weekend, so permit fourteen virtual days while still
        // failing a stopped audit stream instead of hanging the test job.
        tokio::time::timeout(Duration::from_secs(14 * 86_400), async {
            let mut rows = Vec::with_capacity(n);
            while rows.len() < n {
                rows.push(rx.recv().await.expect("the loop keeps emitting audit rows"));
            }
            rows
        })
        .await
        .expect("expected audit rows within fourteen virtual days")
    }

    fn assert_order_update_row_shape(row: &WsEventAuditRow) {
        assert_eq!(row.feed, tickvault_common::feed::Feed::Dhan);
        assert_eq!(
            row.ws_type,
            tickvault_common::ws_event_types::WsType::OrderUpdate
        );
        assert_eq!(row.connection_index, 0);
        assert_eq!(row.pool_size, 1);
        assert_eq!(
            row.dhan_code,
            tickvault_common::ws_event_types::WS_EVENT_NO_DHAN_CODE
        );
        assert_eq!(
            row.trading_date_ist_nanos % (86_400 * 1_000_000_000),
            0,
            "the trading date is an IST midnight"
        );
        assert!(row.event_ts_ist_nanos >= row.trading_date_ist_nanos);
    }

    /// A 127.0.0.1 WebSocket server. Connection `i` reads the login frame, waits
    /// `hold_secs[i]` (0 when absent) and sends a Close frame. Returns the URL,
    /// the login frames received, and the accepted-connection count.
    async fn spawn_close_server(
        hold_secs: Vec<u64>,
    ) -> (String, Arc<Mutex<Vec<String>>>, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind 127.0.0.1");
        let port = listener.local_addr().expect("local addr").port();
        let logins = Arc::new(Mutex::new(Vec::new()));
        let accepted = Arc::new(AtomicUsize::new(0));
        let logins_server = Arc::clone(&logins);
        let accepted_server = Arc::clone(&accepted);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let index = accepted_server.fetch_add(1, Ordering::SeqCst);
                let hold = hold_secs.get(index).copied().unwrap_or(0);
                let logins_conn = Arc::clone(&logins_server);
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    if let Some(Ok(Message::Text(login))) = ws.next().await
                        && let Ok(mut l) = logins_conn.lock()
                    {
                        l.push(login.to_string());
                    }
                    if hold > 0 {
                        tokio::time::sleep(Duration::from_secs(hold)).await;
                    }
                    let _ = ws.close(None).await;
                    while let Some(Ok(_)) = ws.next().await {}
                });
            }
        });
        (format!("ws://127.0.0.1:{port}"), logins, accepted)
    }

    // ---------------------------------------------------------------------------
    // run_order_update_connection — the reconnect loop
    // ---------------------------------------------------------------------------

    /// Off-hours, every connect fails (no token). Attempts 1..=10 retry with
    /// backoff; the 11th exceeds `ORDER_UPDATE_MAX_RECONNECT_ATTEMPTS`, so the loop
    /// sleeps until the next open (SleepEntered/SleepResumed rows), resets the
    /// streak and retries from attempt 1.
    #[test]
    fn test_run_loop_off_hours_failures_exhaust_then_sleep_and_restart_streak() {
        let _guard = lock();
        install_fresh_global_token_manager();
        let recorder = CountingRecorder::default();
        let cal = off_hours_calendar();
        let max = ORDER_UPDATE_MAX_RECONNECT_ATTEMPTS as usize;

        let rows = run_paused(&recorder, || async move {
            let (audit_tx, mut audit_rx) = mpsc::channel(512);
            let (order_tx, _order_rx) = broadcast::channel(16);
            let task = tokio::spawn(run_order_update_connection(
                "ws://127.0.0.1:9".to_string(),
                TEST_CLIENT_ID.to_string(),
                token_handle(None),
                order_tx,
                cal,
                None,
                None,
                None,
                Some(NotificationService::disabled()),
                Some(audit_tx),
                None,
            ));
            // max + 1 failure rows, SleepEntered, SleepResumed, first failure of
            // the next episode.
            let rows = recv_rows(&mut audit_rx, max + 4).await;
            task.abort();
            let _ = task.await;
            rows
        });

        let expected_source =
            tickvault_common::disconnect_cause::classify_disconnect_cause(NO_TOKEN_REASON, None)
                .label();
        for (i, row) in rows.iter().take(max + 1).enumerate() {
            assert_order_update_row_shape(row);
            // One outage: the first failure opens it, the rest continue it.
            let expected_kind = if i == 0 {
                WsEventKind::DisconnectedOffHours
            } else {
                WsEventKind::OutageContinued
            };
            assert_eq!(row.event_kind, expected_kind, "row {i}");
            assert_eq!(row.reason, NO_TOKEN_REASON, "row {i}");
            assert_eq!(row.source, expected_source, "row {i}");
            assert_eq!(row.down_secs, 0, "row {i}");
            assert_eq!(
                row.attempts,
                i64::try_from(i + 1).expect("small"),
                "row {i}"
            );
        }
        let entered = &rows[max + 1];
        let resumed = &rows[max + 2];
        assert_order_update_row_shape(entered);
        assert_order_update_row_shape(resumed);
        assert_eq!(entered.event_kind, WsEventKind::SleepEntered);
        assert_eq!(resumed.event_kind, WsEventKind::SleepResumed);
        assert_eq!(entered.source, "n/a");
        assert_eq!(resumed.source, "n/a");
        assert_eq!(entered.attempts, i64::try_from(max + 1).expect("small"));
        assert_eq!(resumed.attempts, entered.attempts);
        assert!(entered.down_secs > 0, "sleeps until the next market open");
        assert_eq!(resumed.down_secs, entered.down_secs);
        assert!(
            entered.down_secs <= 15 * 86_400,
            "the next open is within the calendar lookahead"
        );
        let restarted = &rows[max + 3];
        assert_eq!(restarted.event_kind, WsEventKind::DisconnectedOffHours);
        assert_eq!(
            restarted.attempts, 1,
            "the post-sleep attempt starts a fresh streak"
        );

        assert_eq!(
            recorder.get("tv_ws_post_close_sleep_total{feed=order_update}"),
            1
        );
        assert!(
            recorder.get("tv_order_update_reconnections_total") >= max as u64,
            "every retried failure goes through the backoff arm"
        );
        assert_eq!(
            recorder.get("tv_order_update_outage_pages_total"),
            0,
            "never paged off-hours"
        );
        assert_eq!(
            recorder.get("tv_telegram_dropped_total{reason=noop_mode}"),
            2,
            "SleepEntered + SleepResumed reach the notifier; a fresh token sends no renewal notice"
        );
        assert_eq!(
            recorder.get("tv_ws_event_audit_dropped_total{reason=full}"),
            0
        );
    }

    /// PR-E runtime gate: while the Dhan feed flag is off the loop does not
    /// connect (no rows); turning it back on resumes, and an off/on cycle resets
    /// the failure streak.
    #[test]
    fn test_run_loop_dhan_feed_flag_holds_the_loop_dormant_and_resets_the_streak() {
        let _guard = lock();
        install_fresh_global_token_manager();
        let recorder = CountingRecorder::default();
        let cal = off_hours_calendar();

        run_paused(&recorder, || async move {
            let (audit_tx, mut audit_rx) = mpsc::channel(512);
            let (order_tx, _order_rx) = broadcast::channel(16);
            let flag = Arc::new(AtomicBool::new(false));
            let task = tokio::spawn(run_order_update_connection(
                "ws://127.0.0.1:9".to_string(),
                TEST_CLIENT_ID.to_string(),
                token_handle(None),
                order_tx,
                cal,
                None,
                None,
                None,
                None,
                Some(audit_tx),
                Some(Arc::clone(&flag)),
            ));
            // Wait past the boot-time market-open defer (virtual time) so the loop
            // is inside the dormant poll when the flag flips.
            let defer_secs = if tickvault_common::market_hours::is_within_market_hours_ist() {
                0
            } else {
                tickvault_common::market_hours::secs_until_next_market_open_ist().max(1)
            };
            tokio::time::sleep(Duration::from_secs(defer_secs + 30)).await;
            assert!(
                audit_rx.try_recv().is_err(),
                "a disabled Dhan feed never dials, so no audit row exists"
            );
            assert!(!task.is_finished(), "the loop idles, it does not exit");

            flag.store(true, Ordering::Relaxed);
            let first = recv_rows(&mut audit_rx, 2).await;
            assert_eq!(first[0].attempts, 1);
            assert_eq!(first[1].attempts, 2);
            assert_eq!(first[0].event_kind, WsEventKind::DisconnectedOffHours);

            // The loop is now in its 500 ms backoff; switch Dhan off again.
            flag.store(false, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_secs(60)).await;
            assert!(
                audit_rx.try_recv().is_err(),
                "dormant again: no dial while the flag is off"
            );

            flag.store(true, Ordering::Relaxed);
            let resumed = recv_rows(&mut audit_rx, 1).await;
            assert_eq!(
                resumed[0].attempts, 1,
                "a Dhan re-enable starts a fresh failure streak"
            );
            task.abort();
            let _ = task.await;
        });
    }

    /// In market hours (trading-day calendar, wall clock 09:00-16:00 IST) the loop
    /// never gives up and pages exactly once per outage episode at the third
    /// failure; off-hours (any other wall time) it never pages and gives up after
    /// the attempt budget. The test asserts whichever branch the clock selects.
    #[test]
    fn test_run_loop_pages_once_per_episode_in_market_hours_and_never_off_hours() {
        let _guard = lock();
        install_fresh_global_token_manager();
        let recorder = CountingRecorder::default();
        let cal = Arc::new(calendar(false));
        let in_hours_before = is_within_market_hours(&cal);
        let rows_wanted = 13;
        let cal_run = Arc::clone(&cal);

        let rows = run_paused(&recorder, || async move {
            let (audit_tx, mut audit_rx) = mpsc::channel(512);
            let (order_tx, _order_rx) = broadcast::channel(16);
            let task = tokio::spawn(run_order_update_connection(
                "ws://127.0.0.1:9".to_string(),
                TEST_CLIENT_ID.to_string(),
                token_handle(None),
                order_tx,
                cal_run,
                None,
                None,
                None,
                Some(NotificationService::disabled()),
                Some(audit_tx),
                None,
            ));
            let rows = recv_rows(&mut audit_rx, rows_wanted).await;
            task.abort();
            let _ = task.await;
            rows
        });
        let in_hours_after = is_within_market_hours(&cal);
        if in_hours_before != in_hours_after {
            // The wall clock crossed 09:00/16:00 IST mid-test; neither branch is
            // pinned. Shape still holds.
            rows.iter().for_each(assert_order_update_row_shape);
            return;
        }

        if in_hours_before {
            for (i, row) in rows.iter().enumerate() {
                assert_order_update_row_shape(row);
                let expected_kind = if i == 0 {
                    WsEventKind::Disconnected
                } else {
                    WsEventKind::OutageContinued
                };
                assert_eq!(row.event_kind, expected_kind, "row {i}");
                assert_eq!(
                    row.attempts,
                    i64::try_from(i + 1).expect("small"),
                    "in market hours the streak keeps growing past the budget"
                );
            }
            assert_eq!(
                recorder.get("tv_order_update_outage_pages_total"),
                1,
                "one HIGH page per outage episode, however long it lasts"
            );
            assert_eq!(
                recorder.get("tv_ws_post_close_sleep_total{feed=order_update}"),
                0
            );
            assert!(
                recorder.get("tv_telegram_dropped_total{reason=noop_mode}") >= 1,
                "the page reached the notifier"
            );
        } else {
            let max = ORDER_UPDATE_MAX_RECONNECT_ATTEMPTS as usize;
            assert_eq!(rows[0].event_kind, WsEventKind::DisconnectedOffHours);
            for row in rows.iter().take(max + 1).skip(1) {
                assert_eq!(row.event_kind, WsEventKind::OutageContinued);
            }
            assert_eq!(rows[max + 1].event_kind, WsEventKind::SleepEntered);
            assert_eq!(recorder.get("tv_order_update_outage_pages_total"), 0);
        }
    }

    /// Clean server closes before the stability window count as failures with a
    /// growing streak, until the budget is spent; off-hours that ends in the
    /// post-close sleep, after which the next close opens a fresh outage. A
    /// session closed right after its login never proved it, so the whole flap
    /// is ONE outage with no come-back row (2026-12-24; it used to write a
    /// `Reconnected` for each refused login).
    #[test]
    fn test_run_loop_clean_close_flap_counts_failures_and_sleeps_off_hours() {
        let _guard = lock();
        install_fresh_global_token_manager();
        install_crypto_provider();
        let recorder = CountingRecorder::default();
        let cal = off_hours_calendar();
        let max = ORDER_UPDATE_MAX_RECONNECT_ATTEMPTS as usize;

        let (rows, logins, accepted) = run_paused(&recorder, || async move {
            let (url, logins, accepted) = spawn_close_server(Vec::new()).await;
            let (audit_tx, mut audit_rx) = mpsc::channel(512);
            let (order_tx, _order_rx) = broadcast::channel(16);
            let task = tokio::spawn(run_order_update_connection(
                url,
                TEST_CLIENT_ID.to_string(),
                token_handle(Some(token_state(86_400))),
                order_tx,
                cal,
                None,
                None,
                None,
                Some(NotificationService::disabled()),
                Some(audit_tx),
                None,
            ));
            // (max+1) clean closes + 2 sleep rows + the next close.
            let rows = recv_rows(&mut audit_rx, max + 4).await;
            task.abort();
            let _ = task.await;
            (rows, logins, accepted)
        });

        for k in 1..=max + 1 {
            let close = &rows[k - 1];
            assert_order_update_row_shape(close);
            assert_eq!(
                close.event_kind,
                if k == 1 {
                    WsEventKind::DisconnectedOffHours
                } else {
                    WsEventKind::OutageContinued
                },
                "close {k}"
            );
            assert_eq!(close.source, "clean close", "close {k}");
            assert_eq!(
                close.attempts,
                i64::try_from(k).expect("small"),
                "close {k}"
            );
        }
        let entered = &rows[max + 1];
        assert_eq!(entered.event_kind, WsEventKind::SleepEntered);
        assert_eq!(entered.attempts, i64::try_from(max + 1).expect("small"));
        assert_eq!(rows[max + 2].event_kind, WsEventKind::SleepResumed);
        let after = &rows[max + 3];
        assert_eq!(
            after.event_kind,
            WsEventKind::DisconnectedOffHours,
            "the first close after the sleep starts a fresh episode"
        );
        assert_eq!(after.attempts, 1);

        let logins = logins.lock().expect("logins").clone();
        assert!(logins.len() > max, "every connect sent the login frame");
        for login in &logins {
            let v: serde_json::Value = serde_json::from_str(login).expect("login is JSON");
            assert_eq!(v["LoginReq"]["MsgCode"], 42);
            assert_eq!(v["LoginReq"]["ClientId"], TEST_CLIENT_ID);
            assert_eq!(v["LoginReq"]["Token"], "eyJ.test-order-update.token");
            assert_eq!(v["UserType"], "SELF");
        }
        assert!(accepted.load(Ordering::SeqCst) > max);
        assert_eq!(
            recorder.get("tv_ws_post_close_sleep_total{feed=order_update}"),
            1
        );
        assert_eq!(recorder.get("tv_order_update_outage_pages_total"), 0);
    }

    /// The clean-close arm pages too: in market hours a dead-token outage
    /// delivered as clean Close frames reaches the same once-per-episode HIGH page
    /// at the third short session. Off-hours it never pages. The test asserts
    /// whichever branch the wall clock selects (trading-day calendar).
    #[test]
    fn test_run_loop_clean_close_flap_pages_once_in_market_hours_only() {
        let _guard = lock();
        install_fresh_global_token_manager();
        install_crypto_provider();
        let recorder = CountingRecorder::default();
        let cal = Arc::new(calendar(false));
        let in_hours_before = is_within_market_hours(&cal);
        let cal_run = Arc::clone(&cal);

        let rows = run_paused(&recorder, || async move {
            let (url, _logins, _accepted) = spawn_close_server(Vec::new()).await;
            let (audit_tx, mut audit_rx) = mpsc::channel(512);
            let (order_tx, _order_rx) = broadcast::channel(16);
            let task = tokio::spawn(run_order_update_connection(
                url,
                TEST_CLIENT_ID.to_string(),
                token_handle(Some(token_state(86_400))),
                order_tx,
                cal_run,
                None,
                None,
                None,
                Some(NotificationService::disabled()),
                Some(audit_tx),
                None,
            ));
            // Six short sessions, none of which proved its login.
            let rows = recv_rows(&mut audit_rx, 6).await;
            task.abort();
            let _ = task.await;
            rows
        });
        let in_hours_after = is_within_market_hours(&cal);
        let closes: Vec<&WsEventAuditRow> =
            rows.iter().filter(|r| r.source == "clean close").collect();
        assert_eq!(closes.len(), 6);
        for (i, close) in closes.iter().enumerate() {
            assert_eq!(close.attempts, i64::try_from(i + 1).expect("small"));
        }
        if in_hours_before != in_hours_after {
            return;
        }
        assert!(
            closes[1..]
                .iter()
                .all(|r| r.event_kind == WsEventKind::OutageContinued),
            "six refused logins are one outage"
        );
        if in_hours_before {
            assert_eq!(closes[0].event_kind, WsEventKind::Disconnected);
            assert_eq!(
                recorder.get("tv_order_update_outage_pages_total"),
                1,
                "the third short session pages once; later ones do not repeat it"
            );
        } else {
            assert_eq!(closes[0].event_kind, WsEventKind::DisconnectedOffHours);
            assert_eq!(recorder.get("tv_order_update_outage_pages_total"), 0);
        }
    }

    /// The come-back row carries the real seconds the line was down. It said 0
    /// for every outage.
    #[test]
    fn test_regression_run_loop_reconnect_row_carries_the_real_down_seconds() {
        let _guard = lock();
        install_fresh_global_token_manager();
        install_crypto_provider();
        let recorder = CountingRecorder::default();
        let cal = off_hours_calendar();

        let rows = run_paused(&recorder, || async move {
            // The first session outlives the stability window, so it is a proven
            // connect, and closes a second later.
            let hold = ORDER_UPDATE_RECONNECT_STABILITY_SECS + 1;
            let (url, _logins, _accepted) = spawn_close_server(vec![hold, 3_600]).await;
            let handle = token_handle(Some(token_state(86_400)));
            let (audit_tx, mut audit_rx) = mpsc::channel(512);
            let (order_tx, _order_rx) = broadcast::channel(16);
            let task = tokio::spawn(run_order_update_connection(
                url,
                TEST_CLIENT_ID.to_string(),
                Arc::clone(&handle),
                order_tx,
                cal,
                None,
                None,
                None,
                Some(NotificationService::disabled()),
                Some(audit_tx),
                None,
            ));
            // Connected, clean close; then the token goes away so the next
            // dials fail, and comes back after the fifth close row.
            let mut rows = recv_rows(&mut audit_rx, 1).await;
            handle.store(Arc::new(None));
            rows.extend(recv_rows(&mut audit_rx, 5).await);
            handle.store(Arc::new(Some(token_state(86_400))));
            rows.extend(recv_rows(&mut audit_rx, 1).await);
            task.abort();
            let _ = task.await;
            rows
        });

        let kinds: Vec<WsEventKind> = rows.iter().map(|r| r.event_kind).collect();
        assert_eq!(
            kinds,
            vec![
                WsEventKind::Connected,
                WsEventKind::DisconnectedOffHours,
                WsEventKind::OutageContinued,
                WsEventKind::OutageContinued,
                WsEventKind::OutageContinued,
                WsEventKind::OutageContinued,
                WsEventKind::Reconnected,
            ]
        );
        // The stable session's close counts as no failure, the four dials do.
        let backoff_ms: u64 = (0..=4).map(compute_reconnect_backoff_ms).sum();
        let back = &rows[6];
        assert!(backoff_ms >= 1_000, "the outage lasts whole seconds");
        assert!(
            back.down_secs >= i64::try_from(backoff_ms / 1_000).expect("small"),
            "down {} s, backoff alone was {backoff_ms} ms",
            back.down_secs
        );
        assert_eq!(rows[..6].iter().map(|r| r.down_secs).sum::<i64>(), 0);
        assert!(
            back.down_secs
                < i64::try_from(backoff_ms / 1_000 + ORDER_UPDATE_RECONNECT_STABILITY_SECS)
                    .expect("small"),
            "the 60 s it took to prove the login are not down time, got {} s",
            back.down_secs
        );
    }

    /// Dhan refuses a login after the dial was answered. Five refused logins
    /// and then an accepted one are ONE outage; they used to be stored as five
    /// healed drops.
    #[test]
    fn test_regression_refused_logins_then_an_accepted_one_are_one_outage() {
        let _guard = lock();
        install_fresh_global_token_manager();
        install_crypto_provider();
        let recorder = CountingRecorder::default();
        let cal = off_hours_calendar();

        let rows = run_paused(&recorder, || async move {
            let (url, _logins, _accepted) = spawn_close_server(vec![0, 0, 0, 0, 0, 3_600]).await;
            let (audit_tx, mut audit_rx) = mpsc::channel(512);
            let (order_tx, _order_rx) = broadcast::channel(16);
            let task = tokio::spawn(run_order_update_connection(
                url,
                TEST_CLIENT_ID.to_string(),
                token_handle(Some(token_state(86_400))),
                order_tx,
                cal,
                None,
                None,
                None,
                Some(NotificationService::disabled()),
                Some(audit_tx),
                None,
            ));
            let rows = recv_rows(&mut audit_rx, 6).await;
            task.abort();
            let _ = task.await;
            rows
        });

        let kinds: Vec<WsEventKind> = rows.iter().map(|r| r.event_kind).collect();
        assert_eq!(
            kinds,
            vec![
                WsEventKind::DisconnectedOffHours,
                WsEventKind::OutageContinued,
                WsEventKind::OutageContinued,
                WsEventKind::OutageContinued,
                WsEventKind::OutageContinued,
                WsEventKind::Reconnected,
            ]
        );
        assert_eq!(rows[5].attempts, 5);
        let backoff_ms: u64 = (1..=5).map(compute_reconnect_backoff_ms).sum();
        assert!(
            rows[5].down_secs >= i64::try_from(backoff_ms / 1_000).expect("small"),
            "the row carries the whole outage, got {} s",
            rows[5].down_secs
        );
        assert_order_update_row_shape(&rows[5]);
    }

    /// A session that survives the stability window ends the outage episode: its
    /// clean close resets the streak to 0 and the next connect is a fresh
    /// `Connected`, not a `Reconnected`.
    #[test]
    fn test_run_loop_stable_session_resets_the_streak_and_next_connect_is_fresh() {
        let _guard = lock();
        install_fresh_global_token_manager();
        install_crypto_provider();
        let recorder = CountingRecorder::default();
        let cal = off_hours_calendar();
        let hold = ORDER_UPDATE_RECONNECT_STABILITY_SECS + 1;

        let rows = run_paused(&recorder, || async move {
            // Connection 0 closes at once (a failure); connections 1 and 2 are
            // held past the stability window; connection 3 closes at once.
            let (url, _logins, _accepted) = spawn_close_server(vec![0, hold, hold, 0]).await;
            let (audit_tx, mut audit_rx) = mpsc::channel(512);
            let (order_tx, _order_rx) = broadcast::channel(16);
            let task = tokio::spawn(run_order_update_connection(
                url,
                TEST_CLIENT_ID.to_string(),
                token_handle(Some(token_state(86_400))),
                order_tx,
                cal,
                None,
                None,
                None,
                Some(NotificationService::disabled()),
                Some(audit_tx),
                None,
            ));
            let rows = recv_rows(&mut audit_rx, 6).await;
            task.abort();
            let _ = task.await;
            rows
        });

        let kinds: Vec<WsEventKind> = rows.iter().map(|r| r.event_kind).collect();
        assert_eq!(
            kinds,
            vec![
                WsEventKind::DisconnectedOffHours,
                WsEventKind::Reconnected,
                WsEventKind::DisconnectedOffHours,
                WsEventKind::Connected,
                WsEventKind::DisconnectedOffHours,
                WsEventKind::OutageContinued,
            ]
        );
        let attempts: Vec<i64> = rows.iter().map(|r| r.attempts).collect();
        assert_eq!(
            attempts,
            vec![1, 1, 0, 0, 0, 1],
            "the stable session's close resets the streak; the next short session starts it again"
        );
        assert_eq!(rows[2].source, "clean close");
        assert_eq!(
            recorder.get("tv_order_update_stable_reconnects_total"),
            1,
            "the recovery is confirmed once, after the window"
        );
    }

    // ---------------------------------------------------------------------------
    // emit_order_update_ws_audit / ws_audit_drop_reason
    // ---------------------------------------------------------------------------

    #[test]
    fn test_emit_ws_audit_without_a_channel_is_a_no_op() {
        let recorder = CountingRecorder::default();
        metrics::with_local_recorder(&recorder, || {
            emit_order_update_ws_audit(None, WsEventKind::Connected, "n/a", "r", 0, 0);
        });
        assert!(
            recorder.counters.lock().expect("map").is_empty(),
            "no channel means nothing to send and nothing to count"
        );
    }

    #[test]
    fn test_emit_ws_audit_sends_one_row_with_the_given_fields() {
        let (tx, mut rx) = mpsc::channel(4);
        emit_order_update_ws_audit(
            Some(&tx),
            WsEventKind::SleepEntered,
            "src-label",
            "reason text",
            u64::MAX,
            7,
        );
        let row = rx.try_recv().expect("one row");
        assert_order_update_row_shape(&row);
        assert_eq!(row.event_kind, WsEventKind::SleepEntered);
        assert_eq!(row.source, "src-label");
        assert_eq!(row.reason, "reason text");
        assert_eq!(row.down_secs, i64::MAX, "u64 down_secs saturates into i64");
        assert_eq!(row.attempts, 7);
        assert_eq!(
            row.subscription,
            tickvault_common::ws_event_types::WsSubscriptionDetail::NONE
        );
        assert!(rx.try_recv().is_err(), "exactly one row");
    }

    #[test]
    fn test_emit_ws_audit_full_channel_drops_the_row_and_counts_full() {
        let recorder = CountingRecorder::default();
        let (tx, mut rx) = mpsc::channel(1);
        metrics::with_local_recorder(&recorder, || {
            emit_order_update_ws_audit(Some(&tx), WsEventKind::Connected, "a", "first", 0, 0);
            emit_order_update_ws_audit(Some(&tx), WsEventKind::Connected, "b", "second", 0, 0);
        });
        assert_eq!(
            recorder.get("tv_ws_event_audit_dropped_total{reason=full}"),
            1
        );
        assert_eq!(rx.try_recv().expect("first row kept").reason, "first");
        assert!(rx.try_recv().is_err(), "the second row was dropped");
    }

    #[test]
    fn test_emit_ws_audit_closed_channel_drops_the_row_and_counts_closed() {
        let recorder = CountingRecorder::default();
        let (tx, rx) = mpsc::channel(4);
        drop(rx);
        metrics::with_local_recorder(&recorder, || {
            emit_order_update_ws_audit(Some(&tx), WsEventKind::Disconnected, "a", "r", 0, 1);
        });
        assert_eq!(
            recorder.get("tv_ws_event_audit_dropped_total{reason=closed}"),
            1
        );
        assert_eq!(
            recorder.get("tv_ws_event_audit_dropped_total{reason=full}"),
            0
        );
    }

    #[test]
    fn test_ws_audit_drop_reason_maps_full_and_closed() {
        let (tx, rx) = mpsc::channel::<WsEventAuditRow>(1);
        let row = || WsEventAuditRow {
            event_ts_ist_nanos: 0,
            trading_date_ist_nanos: 0,
            feed: tickvault_common::feed::Feed::Dhan,
            ws_type: tickvault_common::ws_event_types::WsType::OrderUpdate,
            connection_index: 0,
            pool_size: 1,
            event_kind: WsEventKind::Connected,
            source: String::new(),
            reason: String::new(),
            dhan_code: tickvault_common::ws_event_types::WS_EVENT_NO_DHAN_CODE,
            down_secs: 0,
            attempts: 0,
            market_hours: false,
            subscription: tickvault_common::ws_event_types::WsSubscriptionDetail::NONE,
        };
        tx.try_send(row()).expect("room for one");
        let full = tx.try_send(row()).expect_err("full");
        assert_eq!(ws_audit_drop_reason(&full), "full");
        drop(rx);
        let closed = tx.try_send(row()).expect_err("closed");
        assert_eq!(ws_audit_drop_reason(&closed), "closed");
    }

    // ---------------------------------------------------------------------------
    // emit_in_market_outage_page
    // ---------------------------------------------------------------------------

    #[test]
    fn test_outage_page_counts_and_notifies_when_a_notifier_is_attached() {
        let recorder = CountingRecorder::default();
        let notifier = NotificationService::disabled();
        metrics::with_local_recorder(&recorder, || {
            emit_in_market_outage_page(Some(&notifier), 3, "clean close");
        });
        assert_eq!(recorder.get("tv_order_update_outage_pages_total"), 1);
        assert_eq!(
            recorder.get("tv_telegram_dropped_total{reason=noop_mode}"),
            1,
            "the OrderUpdateDisconnected event reached the notifier"
        );
    }

    #[test]
    fn test_regression_outage_without_a_notifier_counts_no_page() {
        let recorder = CountingRecorder::default();
        metrics::with_local_recorder(&recorder, || {
            emit_in_market_outage_page(None, 5, "io");
        });
        assert_eq!(recorder.get("tv_order_update_outage_pages_total"), 0);
        assert_eq!(
            recorder.get("tv_telegram_dropped_total{reason=noop_mode}"),
            0
        );
    }

    // ---------------------------------------------------------------------------
    // order_update_post_close_sleep
    // ---------------------------------------------------------------------------

    #[test]
    fn test_post_close_sleep_sleeps_until_the_next_open_and_audits_both_edges() {
        let _guard = lock();
        install_fresh_global_token_manager();
        let recorder = CountingRecorder::default();
        let cal = calendar(true);

        let (rows, elapsed, expected_before, expected_after) =
            run_paused(&recorder, || async move {
                let (tx, mut rx) = mpsc::channel(8);
                let notifier = NotificationService::disabled();
                let expected_before = cal
                    .secs_until_next_market_open(Utc::now().timestamp())
                    .expect("next open within the lookahead");
                let start = tokio::time::Instant::now();
                order_update_post_close_sleep(&cal, 11, Some(&notifier), Some(&tx)).await;
                let elapsed = start.elapsed();
                let expected_after = cal
                    .secs_until_next_market_open(Utc::now().timestamp())
                    .expect("next open within the lookahead");
                let rows = recv_rows(&mut rx, 2).await;
                assert!(rx.try_recv().is_err(), "exactly two rows");
                (rows, elapsed, expected_before, expected_after)
            });

        assert_eq!(rows[0].event_kind, WsEventKind::SleepEntered);
        assert_eq!(rows[1].event_kind, WsEventKind::SleepResumed);
        let slept = u64::try_from(rows[0].down_secs).expect("non-negative");
        let lo = expected_after.saturating_sub(2);
        let hi = expected_before.saturating_add(2);
        assert!(
            (lo..=hi).contains(&slept),
            "sleeps until the calendar's next open ({slept} not in [{lo}, {hi}]; before={expected_before}, after={expected_after})"
        );
        assert_eq!(rows[1].down_secs, rows[0].down_secs);
        assert_eq!(rows[0].attempts, 11);
        assert_eq!(
            elapsed,
            Duration::from_secs(slept),
            "the task slept exactly that long"
        );
        assert_eq!(
            recorder.get("tv_ws_post_close_sleep_total{feed=order_update}"),
            1
        );
        assert_eq!(
            recorder.get("tv_telegram_dropped_total{reason=noop_mode}"),
            2,
            "SleepEntered and SleepResumed are sent; a fresh token is not renewed"
        );
        assert_eq!(
            recorder.get("tv_token_force_renewal_total{trigger=ws_wake}"),
            0,
            "a token valid for a day is above the 4h threshold"
        );
    }

    #[test]
    fn test_post_close_sleep_without_notifier_or_audit_channel_still_sleeps() {
        let _guard = lock();
        install_fresh_global_token_manager();
        let recorder = CountingRecorder::default();
        let cal = calendar(true);
        let elapsed = run_paused(&recorder, || async move {
            let start = tokio::time::Instant::now();
            order_update_post_close_sleep(&cal, 1, None, None).await;
            start.elapsed()
        });
        assert!(
            elapsed >= Duration::from_secs(1),
            "it slept until the next open"
        );
        assert_eq!(
            recorder.get("tv_ws_post_close_sleep_total{feed=order_update}"),
            1
        );
        assert_eq!(
            recorder.get("tv_telegram_dropped_total{reason=noop_mode}"),
            0
        );
    }

    #[test]
    fn test_resolve_post_close_sleep_secs_fallback_3600_and_normal() {
        let cal = calendar(true);
        let far_future = 100_000_000_i64 * 86_400; // exceeds NaiveDate range -> calendar returns None
        assert!(cal.secs_until_next_mcx_aware_open(far_future).is_none());
        assert_eq!(
            resolve_post_close_sleep_secs(&cal, far_future),
            3_600,
            "when calendar cannot resolve next open, fallback must be exactly 3,600s"
        );
        assert_eq!(ORDER_UPDATE_POST_CLOSE_FALLBACK_SLEEP_SECS, 3_600);

        let now = Utc::now().timestamp();
        let expected = cal
            .secs_until_next_mcx_aware_open(now)
            .expect("current timestamp resolves next open");
        assert_eq!(resolve_post_close_sleep_secs(&cal, now), expected);
    }

    #[test]
    fn test_is_within_market_hours_at_weekday_trading_vs_holiday_and_muhurat_today() {
        use chrono::{TimeZone, Timelike};
        use tickvault_common::config::MuhuratTradingEntry;

        let make_cal = |holidays: Vec<NseHolidayEntry>, muhurat: Vec<MuhuratTradingEntry>| {
            let cfg = TradingConfig {
                market_open_time: "09:00:00".to_string(),
                market_close_time: "15:30:00".to_string(),
                order_cutoff_time: "15:29:00".to_string(),
                data_collection_start: "09:00:00".to_string(),
                data_collection_end: "15:30:00".to_string(),
                timezone: "Asia/Kolkata".to_string(),
                max_orders_per_second: 10,
                nse_holidays: holidays,
                muhurat_trading_dates: muhurat,
                nse_mock_trading_dates: vec![],
            };
            TradingCalendar::from_config(&cfg).expect("calendar builds")
        };

        // Wednesday 2026-04-15 (summer US EDT): 12:00 / 16:00 / 23:30 IST.
        let wed_1200_ist = Utc.with_ymd_and_hms(2026, 4, 15, 6, 30, 0).unwrap();
        let wed_1600_ist = Utc.with_ymd_and_hms(2026, 4, 15, 10, 30, 0).unwrap();
        let wed_2330_ist = Utc.with_ymd_and_hms(2026, 4, 15, 18, 0, 0).unwrap();
        // Saturday 2026-04-18 12:00:00 IST == 06:30:00 UTC.
        let sat_1200_ist = Utc.with_ymd_and_hms(2026, 4, 18, 6, 30, 0).unwrap();
        // Sunday 2026-11-08 18:30:00 IST == 13:00:00 UTC (inside 18:00..19:15 Muhurat).
        let sun_muhurat = Utc.with_ymd_and_hms(2026, 11, 8, 13, 0, 0).unwrap();

        let regular_cal = make_cal(vec![], vec![]);
        assert!(
            is_within_market_hours_at(&regular_cal, wed_1200_ist),
            "regular weekday 12:00 IST must be within market hours"
        );
        assert!(
            is_within_market_hours_at(&regular_cal, wed_1600_ist),
            "regular weekday 16:00 IST must remain within MCX Choice B evening hours"
        );
        assert!(
            !is_within_market_hours_at(&regular_cal, wed_2330_ist),
            "summer weekday 23:30 IST (exclusive MCX close) must be outside market hours"
        );
        assert!(
            !is_within_market_hours_at(&regular_cal, sat_1200_ist),
            "weekend 12:00 IST must be outside market hours"
        );

        let holiday_wed_cal = make_cal(
            vec![NseHolidayEntry {
                date: "2026-04-15".to_string(),
                name: "Test Holiday".to_string(),
            }],
            vec![],
        );
        assert!(
            !is_within_market_hours_at(&holiday_wed_cal, wed_1200_ist),
            "holiday weekday 12:00 IST must be outside market hours"
        );

        let muhurat_sun_cal = make_cal(
            vec![],
            vec![MuhuratTradingEntry {
                date: "2026-11-08".to_string(),
                name: "Diwali Muhurat".to_string(),
                session_start_ist: "18:00".to_string(),
                session_end_ist: "19:15".to_string(),
            }],
        );
        assert!(
            is_within_market_hours_at(&muhurat_sun_cal, sun_muhurat),
            "active Muhurat session on Sunday must be within market hours"
        );

        // Wall-clock wrapper `is_within_market_hours`: Muhurat covering today (00:00..23:59 IST)
        // returns true regardless of regular hours; holiday-today returns false.
        let now_ist = Utc::now().with_timezone(&ist_offset());
        let today = now_ist.date_naive();
        assert!(!is_within_market_hours(&calendar(true)));
        if now_ist.hour() < 23 || now_ist.minute() < 58 {
            let muhurat_today_cal = make_cal(
                vec![],
                vec![MuhuratTradingEntry {
                    date: today.format("%Y-%m-%d").to_string(),
                    name: "Full-day test Muhurat".to_string(),
                    session_start_ist: "00:00".to_string(),
                    session_end_ist: "23:59".to_string(),
                }],
            );
            assert!(
                is_within_market_hours(&muhurat_today_cal),
                "is_within_market_hours must return true when today has an active Muhurat session"
            );
        }
    }

    // ---------------------------------------------------------------------------
    // connect_and_listen — the pre-dial checks
    // ---------------------------------------------------------------------------

    fn connect_once(
        url: &str,
        handle: &TokenHandle,
    ) -> (Result<(), OrderUpdateConnectionError>, bool) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let cal = calendar(true);
        let (order_tx, _order_rx) = broadcast::channel(4);
        let mut stable = false;
        let result = rt.block_on(connect_and_listen(
            url,
            TEST_CLIENT_ID,
            handle,
            &order_tx,
            &cal,
            None,
            None,
            None,
            None,
            0,
            None,
            &mut stable,
            &mut OrderOutage::default(),
        ));
        (result, stable)
    }

    #[test]
    fn test_connect_without_a_token_fails_with_no_token() {
        let (result, stable) = connect_once("ws://127.0.0.1:9", &token_handle(None));
        assert!(matches!(result, Err(OrderUpdateConnectionError::NoToken)));
        assert!(!stable);
    }

    #[test]
    fn test_connect_with_an_expired_token_fails_before_dialling() {
        let (result, stable) =
            connect_once("ws://127.0.0.1:9", &token_handle(Some(token_state(-60))));
        assert!(matches!(
            result,
            Err(OrderUpdateConnectionError::TokenExpired)
        ));
        assert!(!stable);
    }

    #[test]
    fn test_connect_with_an_unparseable_url_fails_with_connect_error() {
        install_crypto_provider();
        let (result, stable) = connect_once(
            "not a websocket url",
            &token_handle(Some(token_state(3_600))),
        );
        match result {
            Err(OrderUpdateConnectionError::Connect(msg)) => {
                assert!(!msg.is_empty());
                assert!(
                    !msg.contains("eyJ.test-order-update.token"),
                    "the token never appears in a connect error"
                );
            }
            other => panic!("expected Connect error, got {other:?}"),
        }
        assert!(!stable);
    }

    #[test]
    fn test_connect_to_a_closed_port_fails_with_connect_error() {
        install_crypto_provider();
        // Bind then drop to get a port nothing listens on.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .map(|a| a.port())
            .expect("free port");
        let url = format!("ws://127.0.0.1:{port}");
        let (result, stable) = connect_once(&url, &token_handle(Some(token_state(3_600))));
        assert!(
            matches!(result, Err(OrderUpdateConnectionError::Connect(_))),
            "got {result:?}"
        );
        assert!(!stable);
    }

    #[test]
    fn test_run_order_update_connection_dials_and_sends_login_frame() {
        let _guard = lock();
        install_crypto_provider();
        install_fresh_global_token_manager();
        let recorder = CountingRecorder::default();
        let cal = off_hours_calendar();

        let (logins, accepted_count) = run_paused(&recorder, || async move {
            let (url, logins, accepted) = spawn_close_server(vec![0]).await;
            let (audit_tx, mut audit_rx) = mpsc::channel(64);
            let (order_tx, _order_rx) = broadcast::channel(16);
            let task = tokio::spawn(run_order_update_connection(
                url,
                TEST_CLIENT_ID.to_string(),
                token_handle(Some(token_state(3_600))),
                order_tx,
                cal,
                None,
                None,
                None,
                Some(NotificationService::disabled()),
                Some(audit_tx),
                None,
            ));
            let rows = recv_rows(&mut audit_rx, 1).await;
            assert_order_update_row_shape(&rows[0]);
            task.abort();
            let _ = task.await;
            let captured = logins.lock().expect("logins mutex").clone();
            (captured, accepted.load(Ordering::SeqCst))
        });

        assert!(
            accepted_count >= 1,
            "run_order_update_connection must connect to the local server"
        );
        assert!(
            !logins.is_empty(),
            "run_order_update_connection must send the login handshake frame"
        );
        assert!(
            logins[0].contains(TEST_CLIENT_ID),
            "login frame must carry the configured client id"
        );
    }

    #[test]
    fn test_order_update_post_close_sleep_zero_secs_returns_immediately() {
        let _guard = lock();
        let recorder = CountingRecorder::default();
        let cal = calendar(false);
        // Wednesday 2026-07-08 11:00:00 IST == 05:30:00 UTC (regular in-session trading day).
        let in_session_utc = chrono::NaiveDate::from_ymd_opt(2026, 7, 8)
            .expect("valid date")
            .and_hms_opt(5, 30, 0)
            .expect("valid time")
            .and_utc()
            .timestamp();
        assert_eq!(resolve_post_close_sleep_secs(&cal, in_session_utc), 0);

        let (elapsed, received_audit) = run_paused(&recorder, || async move {
            let (audit_tx, mut audit_rx) = mpsc::channel(8);
            let started = tokio::time::Instant::now();
            order_update_post_close_sleep_at(
                &cal,
                in_session_utc,
                1,
                Some(&NotificationService::disabled()),
                Some(&audit_tx),
            )
            .await;
            (started.elapsed(), audit_rx.try_recv().ok())
        });

        assert_eq!(
            elapsed,
            Duration::ZERO,
            "sleep_secs == 0 must return immediately without sleeping"
        );
        assert!(
            received_audit.is_none(),
            "sleep_secs == 0 must not emit SleepEntered audit rows"
        );
        assert_eq!(
            recorder.get("tv_ws_post_close_sleep_total{feed=order_update}"),
            0,
            "sleep_secs == 0 must not increment post-close sleep counter"
        );
    }
}
