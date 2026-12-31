//! Pre-resolved `OnceLock` metric handles for hot API middleware and handlers.
//!
//! Under `#[cfg(not(test))]`, each metric handle resolves once per process via
//! `OnceLock` and executes O(1) atomic increments/observations with zero global
//! registry hash lookups per HTTP request. Under `#[cfg(test)]`, calls resolve
//! dynamically so thread-local `metrics::with_local_recorder` captures remain
//! isolated per test.

/// Prometheus metric name for per-request API latency histogram.
pub(crate) const REQUEST_DURATION_MS_METRIC: &str = "tv_api_request_duration_ms";

/// Prometheus metric name for bearer-auth 401 rejections.
pub(crate) const AUTH_FAILED_TOTAL_METRIC: &str = "tv_api_auth_failed_total";

/// Prometheus metric name for handler TTL/single-flight cache hits.
pub(crate) const CACHE_HITS_TOTAL_METRIC: &str = "tv_api_cache_hits_total";

/// Exhaustive static HTTP method labels (indexed by [`method_index`]).
pub(crate) const METHOD_LABELS: [&str; 10] = [
    "GET", "POST", "PUT", "DELETE", "HEAD", "OPTIONS", "PATCH", "TRACE", "CONNECT", "other",
];

/// Exhaustive static HTTP status labels (indexed by [`status_index`]).
pub(crate) const STATUS_LABELS: [&str; 24] = [
    "200", "201", "202", "204", "304", "400", "401", "403", "404", "405", "408", "409", "413",
    "429", "500", "502", "503", "504", "1xx", "2xx", "3xx", "4xx", "5xx", "other",
];

/// Maps an HTTP method to its fixed index into [`METHOD_LABELS`]. O(1).
#[inline]
pub(crate) fn method_index(method: &axum::http::Method) -> usize {
    match *method {
        axum::http::Method::GET => 0,
        axum::http::Method::POST => 1,
        axum::http::Method::PUT => 2,
        axum::http::Method::DELETE => 3,
        axum::http::Method::HEAD => 4,
        axum::http::Method::OPTIONS => 5,
        axum::http::Method::PATCH => 6,
        axum::http::Method::TRACE => 7,
        axum::http::Method::CONNECT => 8,
        _ => 9,
    }
}

/// Maps an HTTP status code to its fixed index into [`STATUS_LABELS`]. O(1).
#[inline]
pub(crate) fn status_index(status: u16) -> usize {
    match status {
        200 => 0,
        201 => 1,
        202 => 2,
        204 => 3,
        304 => 4,
        400 => 5,
        401 => 6,
        403 => 7,
        404 => 8,
        405 => 9,
        408 => 10,
        409 => 11,
        413 => 12,
        429 => 13,
        500 => 14,
        502 => 15,
        503 => 16,
        504 => 17,
        100..=199 => 18,
        203 | 205..=299 => 19,
        300..=303 | 305..=399 => 20,
        402 | 406..=407 | 410..=412 | 414..=428 | 430..=499 => 21,
        501 | 505..=599 => 22,
        _ => 23,
    }
}

#[inline]
fn build_request_duration_histogram(method_idx: usize, status_idx: usize) -> metrics::Histogram {
    metrics::histogram!(
        REQUEST_DURATION_MS_METRIC,
        "method" => METHOD_LABELS[method_idx],
        "status" => STATUS_LABELS[status_idx],
    )
}

/// Per-cell lazy `OnceLock` table so only `(method, status)` pairs that
/// actually occur are registered in `/metrics`, while every subsequent request
/// resolves its histogram handle in O(1) with zero registry lookup.
#[cfg(not(test))]
static REQUEST_DURATION_MS: [[std::sync::OnceLock<metrics::Histogram>; STATUS_LABELS.len()];
    METHOD_LABELS.len()] =
    [const { [const { std::sync::OnceLock::new() }; STATUS_LABELS.len()] }; METHOD_LABELS.len()];

/// Records `duration_ms` on `tv_api_request_duration_ms{method,status}`. O(1).
#[inline]
pub(crate) fn record_request_duration_ms(method_idx: usize, status_idx: usize, duration_ms: f64) {
    #[cfg(not(test))]
    {
        REQUEST_DURATION_MS[method_idx][status_idx]
            .get_or_init(|| build_request_duration_histogram(method_idx, status_idx))
            .record(duration_ms);
    }
    #[cfg(test)]
    {
        build_request_duration_histogram(method_idx, status_idx).record(duration_ms);
    }
}

#[inline]
fn build_auth_failed_counter() -> metrics::Counter {
    metrics::counter!(AUTH_FAILED_TOTAL_METRIC)
}

#[cfg(not(test))]
static AUTH_FAILED_TOTAL: std::sync::OnceLock<metrics::Counter> = std::sync::OnceLock::new();

/// Returns the pre-resolved `tv_api_auth_failed_total` counter handle. O(1).
#[cfg(not(test))]
#[inline]
pub(crate) fn auth_failed_counter() -> &'static metrics::Counter {
    AUTH_FAILED_TOTAL.get_or_init(build_auth_failed_counter)
}

/// Resolves `tv_api_auth_failed_total` dynamically in tests so thread-local
/// `metrics::with_local_recorder` captures remain isolated.
#[cfg(test)]
#[inline]
pub(crate) fn auth_failed_counter() -> metrics::Counter {
    build_auth_failed_counter()
}

/// O(1) pre-resolved counter macro for `tv_api_auth_failed_total`.
///
/// Preserves the exact `counter!("tv_api_auth_failed_total").increment(...)`
/// shape pinned by `crates/app/tests/auth_failed_alarm_wiring_guard.rs` while
/// eliminating per-401 registry hash lookups in production.
macro_rules! counter {
    ("tv_api_auth_failed_total") => {
        $crate::api_metrics::auth_failed_counter()
    };
}
pub(crate) use counter;

/// Endpoints that emit `tv_api_cache_hits_total{endpoint=...}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum CacheHitEndpoint {
    Board = 0,
    Stats = 1,
    Quote = 2,
    SpeedHealth = 3,
    FnoStocks = 4,
}

impl CacheHitEndpoint {
    const COUNT: usize = 5;

    #[inline]
    const fn as_str(self) -> &'static str {
        match self {
            Self::Board => "board",
            Self::Stats => "stats",
            Self::Quote => "quote",
            Self::SpeedHealth => "speed_health",
            Self::FnoStocks => "fno_stocks",
        }
    }
}

#[inline]
fn build_cache_hit_counter(endpoint: CacheHitEndpoint) -> metrics::Counter {
    metrics::counter!(CACHE_HITS_TOTAL_METRIC, "endpoint" => endpoint.as_str())
}

#[cfg(not(test))]
static CACHE_HITS: [std::sync::OnceLock<metrics::Counter>; CacheHitEndpoint::COUNT] =
    [const { std::sync::OnceLock::new() }; CacheHitEndpoint::COUNT];

/// Increments `tv_api_cache_hits_total{endpoint}` in O(1) with zero registry
/// lookup in production.
#[inline]
pub(crate) fn inc_cache_hit(endpoint: CacheHitEndpoint) {
    #[cfg(not(test))]
    {
        CACHE_HITS[endpoint as usize]
            .get_or_init(|| build_cache_hit_counter(endpoint))
            .increment(1);
    }
    #[cfg(test)]
    {
        build_cache_hit_counter(endpoint).increment(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Method;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct LocalMetricRecorder {
        counters: Arc<Mutex<BTreeMap<String, u64>>>,
        histograms: Arc<Mutex<BTreeMap<String, Vec<f64>>>>,
    }

    fn render_key(key: &metrics::Key) -> String {
        let mut rendered = key.name().to_string();
        for label in key.labels() {
            rendered.push(',');
            rendered.push_str(label.key());
            rendered.push('=');
            rendered.push_str(label.value());
        }
        rendered
    }

    struct RecCounter {
        key: String,
        map: Arc<Mutex<BTreeMap<String, u64>>>,
    }

    impl metrics::CounterFn for RecCounter {
        fn increment(&self, value: u64) {
            if let Ok(mut map) = self.map.lock() {
                *map.entry(self.key.clone()).or_insert(0) += value;
            }
        }
        fn absolute(&self, value: u64) {
            if let Ok(mut map) = self.map.lock() {
                map.insert(self.key.clone(), value);
            }
        }
    }

    struct RecHistogram {
        key: String,
        map: Arc<Mutex<BTreeMap<String, Vec<f64>>>>,
    }

    impl metrics::HistogramFn for RecHistogram {
        fn record(&self, value: f64) {
            if let Ok(mut map) = self.map.lock() {
                map.entry(self.key.clone()).or_default().push(value);
            }
        }
    }

    impl metrics::Recorder for LocalMetricRecorder {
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
            metrics::Counter::from_arc(Arc::new(RecCounter {
                key: render_key(key),
                map: Arc::clone(&self.counters),
            }))
        }
        fn register_gauge(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
            metrics::Gauge::noop()
        }
        fn register_histogram(
            &self,
            key: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Histogram {
            metrics::Histogram::from_arc(Arc::new(RecHistogram {
                key: render_key(key),
                map: Arc::clone(&self.histograms),
            }))
        }
    }

    #[test]
    fn test_method_index_status_index_record_request_duration_ms() {
        let methods = [
            (Method::GET, "GET"),
            (Method::POST, "POST"),
            (Method::PUT, "PUT"),
            (Method::DELETE, "DELETE"),
            (Method::HEAD, "HEAD"),
            (Method::OPTIONS, "OPTIONS"),
            (Method::PATCH, "PATCH"),
            (Method::TRACE, "TRACE"),
            (Method::CONNECT, "CONNECT"),
            (
                Method::from_bytes(b"CUSTOM").expect("custom method"),
                "other",
            ),
        ];
        for (expected_idx, (method, expected_label)) in methods.iter().enumerate() {
            let idx = method_index(method);
            assert_eq!(idx, expected_idx);
            assert_eq!(METHOD_LABELS[idx], *expected_label);
        }

        // Exhaustive u16 coverage across all 24 status slots.
        let mut seen_status_slots = [false; STATUS_LABELS.len()];
        for code in 0..=u16::MAX {
            let idx = status_index(code);
            seen_status_slots[idx] = true;
            assert!(!STATUS_LABELS[idx].is_empty());
        }
        assert!(
            seen_status_slots.iter().all(|seen| *seen),
            "every STATUS_LABELS slot must be reachable"
        );

        let rec = LocalMetricRecorder::default();
        metrics::with_local_recorder(&rec, || {
            record_request_duration_ms(method_index(&Method::GET), status_index(200), 1.5);
            record_request_duration_ms(method_index(&Method::POST), status_index(401), 0.25);
        });
        let hists = rec.histograms.lock().expect("histograms");
        assert_eq!(
            hists.get("tv_api_request_duration_ms,method=GET,status=200"),
            Some(&vec![1.5])
        );
        assert_eq!(
            hists.get("tv_api_request_duration_ms,method=POST,status=401"),
            Some(&vec![0.25])
        );
    }

    #[test]
    fn test_auth_failed_counter_and_inc_cache_hit() {
        let all_endpoints = [
            (CacheHitEndpoint::Board, "board"),
            (CacheHitEndpoint::Stats, "stats"),
            (CacheHitEndpoint::Quote, "quote"),
            (CacheHitEndpoint::SpeedHealth, "speed_health"),
            (CacheHitEndpoint::FnoStocks, "fno_stocks"),
        ];
        assert_eq!(all_endpoints.len(), CacheHitEndpoint::COUNT);

        let rec = LocalMetricRecorder::default();
        metrics::with_local_recorder(&rec, || {
            counter!("tv_api_auth_failed_total").increment(0);
            counter!("tv_api_auth_failed_total").increment(1);
            auth_failed_counter().increment(2);
            for (ep, label) in all_endpoints {
                assert_eq!(ep.as_str(), label);
                inc_cache_hit(ep);
            }
        });

        let counters = rec.counters.lock().expect("counters");
        assert_eq!(counters.get(AUTH_FAILED_TOTAL_METRIC), Some(&3));
        for (_, label) in all_endpoints {
            assert_eq!(
                counters.get(&format!("{CACHE_HITS_TOTAL_METRIC},endpoint={label}")),
                Some(&1)
            );
        }
    }
}
