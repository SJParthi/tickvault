//! A thread-scoped `metrics` recorder for tests that assert on values.
//! Install with `metrics::with_local_recorder`, never globally.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

/// Totals by `name{label=value,...}`; a series registered at 0 is present.
#[derive(Clone, Default)]
pub(crate) struct MetricTotals {
    counters: Arc<Mutex<HashMap<String, u64>>>,
    gauges: Arc<Mutex<HashMap<String, f64>>>,
}

impl MetricTotals {
    /// Total of one exact series, `None` when it was never registered.
    pub(crate) fn counter(&self, series: &str) -> Option<u64> {
        self.counters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(series)
            .copied()
    }

    /// Last value set on one exact series.
    pub(crate) fn gauge(&self, series: &str) -> Option<f64> {
        self.gauges
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(series)
            .copied()
    }
}

struct CounterSlot {
    series: String,
    totals: MetricTotals,
}

impl metrics::CounterFn for CounterSlot {
    fn increment(&self, value: u64) {
        *self
            .totals
            .counters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(self.series.clone())
            .or_insert(0) += value;
    }

    fn absolute(&self, value: u64) {
        self.totals
            .counters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(self.series.clone(), value);
    }
}

struct GaugeSlot {
    series: String,
    totals: MetricTotals,
}

impl GaugeSlot {
    fn change(&self, apply: impl FnOnce(f64) -> f64) {
        let mut gauges = self
            .totals
            .gauges
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let value = gauges.entry(self.series.clone()).or_insert(0.0);
        *value = apply(*value);
    }
}

impl metrics::GaugeFn for GaugeSlot {
    fn increment(&self, value: f64) {
        self.change(|now| now + value);
    }

    fn decrement(&self, value: f64) {
        self.change(|now| now - value);
    }

    fn set(&self, value: f64) {
        self.change(|_| value);
    }
}

fn series_of(key: &metrics::Key) -> String {
    let mut labels: Vec<String> = key
        .labels()
        .map(|label| format!("{}={}", label.key(), label.value()))
        .collect();
    if labels.is_empty() {
        return key.name().to_string();
    }
    labels.sort();
    format!("{}{{{}}}", key.name(), labels.join(","))
}

impl metrics::Recorder for MetricTotals {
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

    fn register_counter(&self, key: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Counter {
        metrics::Counter::from_arc(Arc::new(CounterSlot {
            series: series_of(key),
            totals: self.clone(),
        }))
    }

    fn register_gauge(&self, key: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
        metrics::Gauge::from_arc(Arc::new(GaugeSlot {
            series: series_of(key),
            totals: self.clone(),
        }))
    }

    fn register_histogram(
        &self,
        _: &metrics::Key,
        _: &metrics::Metadata<'_>,
    ) -> metrics::Histogram {
        metrics::Histogram::noop()
    }
}
