//! `GET /api/debug/coverage`: the latest coverage page as plain text.
//!
//! The app writes the page once each trading day after the close
//! (`coverage_report_boot`): what it wanted to record, what it recorded, and
//! what it missed, by name. This handler only reads that file, through the
//! same capped read every other debug file uses. Bearer-gated like them.
//! `404` until the first report has been written.

use std::path::Path;

use axum::http::{StatusCode, header};

use tickvault_storage::instrument_coverage_persistence::COVERAGE_REPORT_LATEST_PATH;

/// Max concurrent in-flight coverage file reads, matching `debug.rs`'s heavy
/// debug concurrency limit (2) so concurrent scrapes cannot stack multiple
/// 10 MiB file-read buffers.
const COVERAGE_HEAVY_CONCURRENCY_LIMIT: usize = 2;
static COVERAGE_HEAVY_SEMAPHORE: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(COVERAGE_HEAVY_CONCURRENCY_LIMIT);

/// Serves the newest coverage page. O(page bytes), cold.
// TEST-EXEMPT: async handler, tested by test_coverage_latest_serves_the_page_as_text_and_404s_without_one below.
pub async fn coverage_latest() -> (StatusCode, [(header::HeaderName, &'static str); 2], String) {
    coverage_page(Path::new(COVERAGE_REPORT_LATEST_PATH)).await
}

async fn coverage_page(
    path: &Path,
) -> (StatusCode, [(header::HeaderName, &'static str); 2], String) {
    coverage_page_with_semaphore(path, &COVERAGE_HEAVY_SEMAPHORE).await
}

async fn coverage_page_with_semaphore(
    path: &Path,
    semaphore: &tokio::sync::Semaphore,
) -> (StatusCode, [(header::HeaderName, &'static str); 2], String) {
    let Ok(_permit) = semaphore.try_acquire() else {
        tracing::warn!(
            context = "coverage_latest_concurrency",
            "debug coverage blocking-pool concurrency limit reached"
        );
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            "{\"error\":\"too many concurrent coverage reads\"}".to_string(),
        );
    };
    super::debug::read_text_file(path, "text/plain; charset=utf-8").await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_coverage_latest_serves_the_page_as_text_and_404s_without_one() {
        let dir = std::env::temp_dir().join(format!("tv-coverage-page-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test dir");
        let path = dir.join("coverage-latest.txt");
        let (status, _, body) = coverage_page(&path).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("not found"), "{body}");

        std::fs::write(&path, "Coverage for 2026-12-24\n").expect("write page");
        let (status, headers, body) = coverage_page(&path).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[0].1, "text/plain; charset=utf-8");
        assert_eq!(headers[1].1, "no-store");
        assert_eq!(body, "Coverage for 2026-12-24\n");
        std::fs::remove_dir_all(&dir).expect("clean up");

        // The public handler reads the fixed path; no page exists beside the
        // test binary, so it answers, and never with a 500.
        let (status, _, _) = coverage_latest().await;
        assert_ne!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn test_wave42_coverage_semaphore_and_market_halt_muhurat() {
        // 1. Exhaust a limit-2 coverage semaphore -> 503 with Cache-Control: no-store.
        // Uses an isolated semaphore with the production constant so parallel tests
        // calling `coverage_latest` cannot flake on the global static semaphore.
        assert_eq!(COVERAGE_HEAVY_CONCURRENCY_LIMIT, 2);
        let sem = tokio::sync::Semaphore::new(COVERAGE_HEAVY_CONCURRENCY_LIMIT);
        let p1 = sem.try_acquire().expect("first permit");
        let p2 = sem.try_acquire().expect("second permit");
        assert!(sem.try_acquire().is_err());

        let (status, headers, body) =
            coverage_page_with_semaphore(Path::new("/nonexistent-coverage.txt"), &sem).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(headers[0], (header::CONTENT_TYPE, "application/json"));
        assert_eq!(headers[1], (header::CACHE_CONTROL, "no-store"));
        assert!(
            body.contains("too many concurrent coverage reads"),
            "{body}"
        );

        drop(p2);
        drop(p1);
        // Once permits are released, coverage_page serves normally again (404 for absent path).
        let (status_after, _, _) =
            coverage_page_with_semaphore(Path::new("/nonexistent-coverage.txt"), &sem).await;
        assert_eq!(status_after, StatusCode::NOT_FOUND);

        // 2. Market halt Muhurat evening resume_at acceptance & boundaries + Cache-Control: no-store.
        let day: i64 = 20_765; // 2026-11-08 (Diwali Sunday Muhurat)
        let muhurat = Some((18 * 3_600, 19 * 3_600)); // 18:00..19:00 IST
        let now_evening = day * 86_400 + 18 * 3_600 + 10 * 60; // 18:10 IST
        let halt_req = |at: &str| super::super::market_halt::MarketHaltRequest {
            action: "halt".to_owned(),
            resume_at: Some(at.to_owned()),
        };
        // Evening resume_at before Muhurat close (18:45 < 19:00) is accepted.
        let ok = super::super::market_halt::command_from_with_muhurat(
            &halt_req("18:45"),
            now_evening,
            muhurat,
            false,
        );
        assert_eq!(
            ok,
            Ok(tickvault_common::market_halt::HaltCommand::Halt {
                resume_at: Some(day * 86_400 + 18 * 3_600 + 45 * 60),
            })
        );
        // At or after Muhurat close (19:00) is refused.
        assert!(
            super::super::market_halt::command_from_with_muhurat(
                &halt_req("19:00"),
                now_evening,
                muhurat,
                false,
            )
            .is_err()
        );
        // On a Muhurat day without explicit times yet, allow up to MUHURAT_PERSIST_END_SECS_OF_DAY_IST (19:30).
        assert!(
            super::super::market_halt::command_from_with_muhurat(
                &halt_req("19:29"),
                now_evening,
                None,
                true,
            )
            .is_ok()
        );
        assert!(
            super::super::market_halt::command_from_with_muhurat(
                &halt_req("19:30"),
                now_evening,
                None,
                true,
            )
            .is_err()
        );
        // On an ordinary day, 18:45 is refused (cutoff remains 15:30).
        assert!(
            super::super::market_halt::command_from_with_muhurat(
                &halt_req("18:45"),
                day * 86_400 + 14 * 3_600,
                None,
                false,
            )
            .is_err()
        );

        // 3. Both GET and POST /api/market-halt emit Cache-Control: no-store.
        let get_resp = super::super::market_halt::get_market_halt().await;
        assert_eq!(
            get_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let post_resp = super::super::market_halt::set_market_halt(axum::Json(
            super::super::market_halt::MarketHaltRequest {
                action: "clear".to_owned(),
                resume_at: None,
            },
        ))
        .await;
        assert_eq!(
            post_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        // 4. speed_health Muhurat awareness: evening Muhurat is judged in continuous trading & every_socket_due.
        assert!(
            super::super::speed_health::in_continuous_trading_with_muhurat(
                now_evening,
                muhurat,
                None
            )
        );
        assert!(super::super::speed_health::every_socket_due_with_muhurat(
            now_evening,
            muhurat,
            None
        ));
        // Outside Muhurat window (e.g. 10:00 AM or 19:00 PM on Muhurat-only day) is false.
        assert!(
            !super::super::speed_health::in_continuous_trading_with_muhurat(
                day * 86_400 + 10 * 3_600,
                muhurat,
                None,
            )
        );
        assert!(!super::super::speed_health::every_socket_due_with_muhurat(
            day * 86_400 + 19 * 3_600,
            muhurat,
            None,
        ));
        // Ordinary day evening 18:10 stays false.
        assert!(
            !super::super::speed_health::in_continuous_trading_with_muhurat(
                now_evening,
                None,
                None
            )
        );
        assert!(!super::super::speed_health::every_socket_due_with_muhurat(
            now_evening,
            None,
            None
        ));
    }
}
