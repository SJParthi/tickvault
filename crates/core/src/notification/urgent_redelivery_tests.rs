//! Tests for the minutes-long re-send of High/Critical pages, against a
//! loopback Telegram that answers a scripted list of statuses.

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::notification::episode::{EpisodeConfig, EpisodeFamily, EpisodeRole};
use crate::test_support::metric_totals::MetricTotals;

const DROPPED: &str = "tv_telegram_dropped_total{reason=send_failed}";

/// Paces in milliseconds.
const FAST: RedeliveryTimings = RedeliveryTimings {
    initial: Duration::from_millis(5),
    cap: Duration::from_millis(20),
    budget: Duration::from_secs(30),
    spacing: Duration::from_millis(1),
};

/// Never re-sends by itself inside a test.
const IDLE: RedeliveryTimings = RedeliveryTimings {
    initial: Duration::from_secs(3600),
    cap: Duration::from_secs(3600),
    budget: Duration::from_secs(3600),
    spacing: Duration::from_secs(3600),
};

const KEY: EpisodeKey = EpisodeKey {
    family: EpisodeFamily::MainFeedWs,
    conn: 0,
};

type Texts = Arc<Mutex<Vec<String>>>;

/// Answers request N with `statuses[N]` (the last one repeats) and records
/// the `text` of every request.
async fn scripted_telegram(statuses: Vec<u16>) -> (String, Texts) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let texts: Texts = Arc::default();
    let seen = Arc::clone(&texts);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut raw = Vec::new();
            let mut buf = [0_u8; 4096];
            let body = loop {
                let read = stream.read(&mut buf).await.unwrap_or(0);
                if read == 0 {
                    break None;
                }
                raw.extend_from_slice(&buf[..read]);
                let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&raw[end + 4..]) {
                    break Some(json);
                }
            };
            let Some(body) = body else { continue };
            let index = {
                let mut texts = seen.lock().unwrap();
                texts.push(body["text"].as_str().unwrap_or_default().to_string());
                texts.len() - 1
            };
            let status = statuses[index.min(statuses.len() - 1)];
            let answer = r#"{"ok":true,"result":{"message_id":777}}"#;
            let response = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    (base_url, texts)
}

fn queue_to(
    base_url: &str,
    timings: RedeliveryTimings,
) -> (Arc<UrgentRedelivery>, Arc<EpisodeRegistry>) {
    let episodes = Arc::new(EpisodeRegistry::new());
    let queue = UrgentRedelivery::new(Some(RedeliveryTransport {
        client: reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap(),
        base_url: base_url.to_string(),
        bot_token: SecretString::from("test-bot-token".to_string()),
        chat_id: "1".to_string(),
        episodes: Arc::clone(&episodes),
        episode_lock: Arc::new(tokio::sync::Mutex::new(())),
    }))
    .retimed(timings);
    (Arc::new(queue), episodes)
}

fn page(text: &str) -> UrgentPage {
    UrgentPage::single(Severity::High, "Custom", text, None)
}

fn episode_page(text: &str, had_bubble: bool) -> UrgentPage {
    UrgentPage::single(
        Severity::High,
        "WebSocketDisconnected",
        text,
        Some(EpisodeLink {
            key: KEY,
            had_bubble,
        }),
    )
}

async fn until_empty(queue: &UrgentRedelivery) {
    for _ in 0..1_000 {
        if queue.waiting() == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the queue never emptied: {} waiting", queue.waiting());
}

/// Runs `body` on one thread, so the background task records there too.
fn with_totals<F: std::future::Future<Output = ()>>(body: F) -> MetricTotals {
    let totals = MetricTotals::default();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    metrics::with_local_recorder(&totals, || runtime.block_on(body));
    totals
}

fn outcome(totals: &MetricTotals, label: &str) -> Option<u64> {
    totals.counter(&format!("tv_telegram_redelivery_total{{outcome={label}}}"))
}

#[test]
fn test_retimed_queue_resends_a_page_until_accepted_then_never_again() {
    let totals = with_totals(async {
        let (base_url, texts) = scripted_telegram(vec![500, 429, 200]).await;
        let (queue, _) = queue_to(&base_url, FAST);
        assert!(queue.offer(page("feed is down")));
        until_empty(&queue).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let texts = texts.lock().unwrap().clone();
        assert_eq!(texts.len(), 3, "two failures, one accepted, no more");
        assert!(texts[2].starts_with("feed is down\n\nSent late: first tried at "));
        // The task ended with the queue; a new page starts it again.
        assert!(queue.offer(page("second")));
        until_empty(&queue).await;
    });
    assert_eq!(outcome(&totals, "queued"), Some(2));
    assert_eq!(outcome(&totals, "delivered"), Some(2));
    assert_eq!(outcome(&totals, "gave_up"), Some(0), "registered at 0");
    assert_eq!(totals.counter(DROPPED), None, "a delivered page is no loss");
}

#[tokio::test]
async fn test_accepted_part_of_a_long_page_is_never_sent_again() {
    let (base_url, texts) = scripted_telegram(vec![200, 500, 200]).await;
    let (queue, _) = queue_to(&base_url, FAST);
    assert!(queue.offer(UrgentPage {
        parts: VecDeque::from(["one".to_string(), "two".to_string()]),
        ..page("")
    }));
    until_empty(&queue).await;
    let texts = texts.lock().unwrap().clone();
    let count = |part: &str| texts.iter().filter(|t| t.starts_with(part)).count();
    assert_eq!((count("one"), count("two")), (1, 2), "{texts:?}");
}

#[test]
fn test_spent_budget_gives_up_and_counts_each_page_once() {
    let totals = with_totals(async {
        let (base_url, texts) = scripted_telegram(vec![500]).await;
        let (queue, _) = queue_to(
            &base_url,
            RedeliveryTimings {
                budget: Duration::ZERO,
                ..FAST
            },
        );
        assert!(queue.offer(page("one")));
        assert!(queue.offer(page("two")));
        until_empty(&queue).await;
        assert_eq!(texts.lock().unwrap().len(), 1);
    });
    assert_eq!(totals.counter(DROPPED), Some(2));
    assert_eq!(outcome(&totals, "gave_up"), Some(2));
}

#[test]
fn test_page_telegram_refuses_is_not_retried() {
    let totals = with_totals(async {
        let (base_url, texts) = scripted_telegram(vec![400, 200]).await;
        let (queue, _) = queue_to(&base_url, FAST);
        assert!(queue.offer(page("bad markup")));
        assert!(queue.offer(page("good")));
        until_empty(&queue).await;
        assert_eq!(texts.lock().unwrap().len(), 2);
    });
    assert_eq!(totals.counter(DROPPED), Some(1));
    assert_eq!(outcome(&totals, "delivered"), Some(1));
}

#[tokio::test]
async fn test_keep_failed_takes_only_urgent_pages_that_can_still_pass() {
    let (queue, _) = queue_to("http://127.0.0.1:1", IDLE);
    let passing = TelegramSendOutcome::Transient {
        retry_after_secs: None,
    };
    let medium = UrgentPage {
        severity: Severity::Medium,
        ..page("x")
    };
    assert!(!queue.keep_failed(passing, medium));
    assert!(!queue.keep_failed(TelegramSendOutcome::Permanent, page("x")));
    assert!(!queue.keep_failed(TelegramSendOutcome::Success, page("x")));
    assert_eq!(queue.waiting(), 0);
    assert!(queue.keep_failed(passing, page("x")));
    assert_eq!(queue.waiting(), 1);
    // No-op mode has nothing to send with: the caller counts the page.
    assert!(!Arc::new(UrgentRedelivery::new(None)).offer(page("x")));
}

#[test]
fn test_offer_refuses_a_page_when_the_queue_is_full() {
    let totals = with_totals(async {
        let (queue, _) = queue_to("http://127.0.0.1:1", IDLE);
        for _ in 0..URGENT_REDELIVERY_CAPACITY {
            assert!(queue.offer(page("x")));
        }
        assert!(!queue.offer(page("one too many")));
        assert_eq!(queue.waiting(), URGENT_REDELIVERY_CAPACITY);
    });
    assert_eq!(outcome(&totals, "queue_full"), Some(1));
}

#[tokio::test]
async fn test_forget_episode_drops_only_that_episodes_waiting_page() {
    let (queue, _) = queue_to("http://127.0.0.1:1", IDLE);
    assert!(queue.offer(episode_page("first", false)));
    assert!(queue.offer(page("other")));
    assert!(queue.offer(episode_page("newer", false)));
    assert_eq!(queue.waiting(), 2);
    let texts: Vec<String> = queue
        .lock_state()
        .pages
        .iter()
        .filter_map(|waiting| waiting.page.parts.front().cloned())
        .collect();
    assert_eq!(texts, ["other", "newer"]);
    queue.forget_episode(KEY);
    assert_eq!(queue.waiting(), 1, "only the episode's page is dropped");
}

#[tokio::test]
async fn test_delivered_episode_page_records_its_message_id() {
    let (base_url, _texts) = scripted_telegram(vec![200]).await;
    let (queue, episodes) = queue_to(&base_url, FAST);
    let _ = episodes.apply_event(
        KEY,
        EpisodeRole::Open,
        Severity::High,
        0,
        epoch_ms_now(),
        &EpisodeConfig::default(),
    );
    assert!(queue.offer(episode_page("down", false)));
    until_empty(&queue).await;
    assert_eq!(episodes.snapshot()[0].message_id, Some(777));
}

#[tokio::test]
async fn test_page_of_a_closed_episode_says_it_cleared_or_is_dropped() {
    let (base_url, texts) = scripted_telegram(vec![200]).await;
    let (queue, _episodes) = queue_to(&base_url, FAST);
    // Nothing about this episode ever arrived: tell the operator, and say
    // that it is over.
    assert!(queue.offer(episode_page("down", false)));
    until_empty(&queue).await;
    assert!(texts.lock().unwrap()[0].ends_with("This problem has since cleared."));
    // This one had a message and a close line already.
    assert!(queue.offer(episode_page("down again", true)));
    until_empty(&queue).await;
    assert_eq!(texts.lock().unwrap().len(), 1);
}

#[test]
fn test_flush_at_shutdown_tries_once_then_counts_what_is_left() {
    let totals = with_totals(async {
        let (base_url, texts) = scripted_telegram(vec![200, 500]).await;
        let (queue, _) = queue_to(&base_url, IDLE);
        for text in ["one", "two", "three"] {
            assert!(queue.offer(page(text)));
        }
        queue.flush_at_shutdown().await;
        assert_eq!(texts.lock().unwrap().len(), 2, "stops at the first failure");
        assert_eq!(queue.waiting(), 0);
        assert!(!queue.offer(page("late")), "closed: the sender counts it");
    });
    assert_eq!(outcome(&totals, "delivered"), Some(1));
    assert_eq!(totals.counter(DROPPED), Some(2));
}

#[tokio::test]
async fn test_failed_page_goes_behind_the_others() {
    let (queue, _) = queue_to("http://127.0.0.1:1", IDLE);
    for text in ["one", "two", "three"] {
        assert!(queue.offer(page(text)));
    }
    queue.after_transient_failure(Instant::now());
    let first = queue.lock_state().pages[0].page.parts[0].clone();
    assert_eq!(first, "two");
    assert_eq!(queue.waiting(), 3);
}

#[test]
fn test_production_pacing_lasts_minutes_and_is_bounded() {
    let timings = RedeliveryTimings::default();
    assert!(timings.budget >= Duration::from_secs(300));
    assert!(timings.budget <= Duration::from_secs(1_800));
    assert!(timings.initial < timings.cap && timings.cap < timings.budget);
}

#[test]
fn test_render_late_names_the_first_try_in_ist() {
    // 2026-12-24T05:02:00Z = 10:32 AM IST.
    let first_try = 1_798_088_520_000;
    assert_eq!(
        render_late("body", first_try, false),
        "body\n\nSent late: first tried at 10:32 AM IST."
    );
    assert_eq!(
        render_late("body", first_try, true),
        "body\n\nSent late: first tried at 10:32 AM IST. This problem has since cleared."
    );
}
