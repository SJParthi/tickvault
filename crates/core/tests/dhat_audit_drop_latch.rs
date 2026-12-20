//! DHAT zero-allocation test for [`increment_audit_dropped_counter`] (Wave-33).
//!
//! Separate binary because DHAT allows only one profiler per process.
//!
//! Before Wave-33, `record_audit_try_send` passed a runtime variable
//! (`"reason" => metric_reason`) into `metrics::counter!`, forcing the macro
//! to heap-allocate a `Vec<metrics::Label>` on every dropped audit event on
//! the socket read/drain hot path. Matching the fixed `&'static str` reasons
//! onto literal `"reason" => "..."` arms allows `metrics::counter!` to emit
//! static `Key` slices with strictly **0 heap allocations**.

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

mod dhat_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use metrics::{Counter, Gauge, Histogram, Key, KeyName, Metadata, Recorder, SharedString, Unit};
use tickvault_core::websocket::audit_drop_latch::{DropLatch, increment_audit_dropped_counter};

const ROUNDS: u64 = 10_000;

/// Zero-allocation recorder whose `register_counter` returns an `Arc::clone`
/// of a pre-allocated slot (0 heap blocks per call).
struct ZeroAllocAuditRecorder {
    live_feed_lifecycle: Arc<AtomicU64>,
    subscription_change: Arc<AtomicU64>,
    live_feed_forward: Arc<AtomicU64>,
    full: Arc<AtomicU64>,
    closed: Arc<AtomicU64>,
    other: Arc<AtomicU64>,
    unexpected: Arc<AtomicU64>,
}

impl ZeroAllocAuditRecorder {
    fn new() -> Self {
        Self {
            live_feed_lifecycle: Arc::new(AtomicU64::new(0)),
            subscription_change: Arc::new(AtomicU64::new(0)),
            live_feed_forward: Arc::new(AtomicU64::new(0)),
            full: Arc::new(AtomicU64::new(0)),
            closed: Arc::new(AtomicU64::new(0)),
            other: Arc::new(AtomicU64::new(0)),
            unexpected: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl Recorder for ZeroAllocAuditRecorder {
    fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}

    fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
        let mut reason = None;
        for label in key.labels() {
            if label.key() == "reason" {
                reason = Some(label.value());
                break;
            }
        }
        let target = if key.name() == "tv_ws_event_audit_dropped_total" {
            match reason {
                Some("live_feed_lifecycle") => &self.live_feed_lifecycle,
                Some("subscription_change") => &self.subscription_change,
                Some("live_feed_forward") => &self.live_feed_forward,
                Some("full") => &self.full,
                Some("closed") => &self.closed,
                Some("other") => &self.other,
                _ => &self.unexpected,
            }
        } else {
            &self.unexpected
        };
        let concrete = Arc::clone(target);
        let handle: Arc<dyn metrics::CounterFn + Send + Sync> = concrete;
        Counter::from_arc(handle)
    }

    fn register_gauge(&self, _: &Key, _: &Metadata<'_>) -> Gauge {
        Gauge::noop()
    }

    fn register_histogram(&self, _: &Key, _: &Metadata<'_>) -> Histogram {
        Histogram::noop()
    }
}

#[test]
fn dhat_increment_audit_dropped_counter_is_zero_alloc() {
    let recorder: &'static ZeroAllocAuditRecorder =
        Box::leak(Box::new(ZeroAllocAuditRecorder::new()));
    metrics::set_global_recorder(recorder).expect("install zero-alloc metrics recorder");

    let latch = DropLatch::new();
    let reasons: [&'static str; 6] = [
        "live_feed_lifecycle",
        "subscription_change",
        "live_feed_forward",
        "full",
        "closed",
        "unknown_custom_reason",
    ];

    // Warm up every arm once before starting the DHAT profiler.
    for reason in reasons {
        increment_audit_dropped_counter(reason);
    }

    let _profiler = dhat::Profiler::builder().testing().build();

    let (bytes, blocks) = dhat_support::measure_with_phantom_retry(
        0,
        0,
        || {},
        || {
            for _ in 0..ROUNDS {
                for reason in reasons {
                    increment_audit_dropped_counter(reason);
                }
                let _ = latch.on_drop();
                let _ = latch.on_ok();
            }
        },
    );

    assert_eq!(
        blocks, 0,
        "increment_audit_dropped_counter allocated {blocks} blocks ({bytes} bytes) over \
         {ROUNDS} rounds across all 6 reason arms — hot-path metric emission must stay 0-alloc"
    );
    assert_eq!(
        recorder.unexpected.load(Ordering::Relaxed),
        0,
        "unexpected metric key or reason label observed"
    );
    for (name, counter) in [
        ("live_feed_lifecycle", &recorder.live_feed_lifecycle),
        ("subscription_change", &recorder.subscription_change),
        ("live_feed_forward", &recorder.live_feed_forward),
        ("full", &recorder.full),
        ("closed", &recorder.closed),
        ("other", &recorder.other),
    ] {
        let seen = counter.load(Ordering::Relaxed);
        assert!(
            seen > ROUNDS,
            "anti-vacuity: reason `{name}` recorded only {seen} increments (expected > {ROUNDS})"
        );
    }
}
