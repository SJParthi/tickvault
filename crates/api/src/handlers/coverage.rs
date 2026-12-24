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

/// Serves the newest coverage page. O(page bytes), cold.
// TEST-EXEMPT: async handler, tested by test_coverage_latest_serves_the_page_as_text_and_404s_without_one below.
pub async fn coverage_latest() -> (StatusCode, [(header::HeaderName, &'static str); 2], String) {
    coverage_page(Path::new(COVERAGE_REPORT_LATEST_PATH)).await
}

async fn coverage_page(
    path: &Path,
) -> (StatusCode, [(header::HeaderName, &'static str); 2], String) {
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
}
