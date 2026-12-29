//! Pre-resolved `OnceLock` metric handle tables for live subscription swaps,
//! in-place resubscribes, and initial subscribe dispatch (`pool_supervisor`).
//!
//! Under `#[cfg(not(test))]`, each family resolves its handles once and
//! indexes in O(1) with zero per-call label allocation. Under `#[cfg(test)]`,
//! calls resolve dynamically so thread-local `metrics::with_local_recorder`
//! captures remain isolated per test.

use std::time::Duration;

use crate::websocket::pool_budget::DhanEndpointType;

use super::{
    INPLACE_CHANGE_METRIC, INPLACE_CHANGE_OUTCOMES, INPLACE_INSTRUMENTS_METRIC, InPlaceLeg,
    SUBSCRIBE_DISPATCH_FAILED_METRIC, SUBSCRIBE_DISPATCH_MS_METRIC, SWAP_TOTAL_METRIC,
    SWAP_WIRE_MS_METRIC,
};

const ENDPOINT_COUNT: usize = DhanEndpointType::ALL.len();
const INPLACE_LEGS: [InPlaceLeg; 2] = [InPlaceLeg::Unsubscribe, InPlaceLeg::Subscribe];

const fn endpoint_index(endpoint: DhanEndpointType) -> usize {
    match endpoint {
        DhanEndpointType::MainFeed => 0,
        DhanEndpointType::Depth20 => 1,
        DhanEndpointType::Depth200 => 2,
        DhanEndpointType::OrderUpdate => 3,
    }
}

const fn leg_index(leg: InPlaceLeg) -> usize {
    match leg {
        InPlaceLeg::Unsubscribe => 0,
        InPlaceLeg::Subscribe => 1,
    }
}

fn inplace_outcome_index(outcome: &str) -> Option<usize> {
    match outcome {
        "applied" => Some(0),
        "no_op" => Some(1),
        "refused_not_held" => Some(2),
        "refused_over_cap" => Some(3),
        "refused_halted_805" => Some(4),
        "stopped" => Some(5),
        "replay_pending" => Some(6),
        "emptied_redial" => Some(7),
        _ => None,
    }
}

fn build_swap_wire_ms_table() -> [[metrics::Histogram; INPLACE_LEGS.len()]; ENDPOINT_COUNT] {
    std::array::from_fn(|e| {
        std::array::from_fn(|l| {
            metrics::histogram!(
                SWAP_WIRE_MS_METRIC,
                "endpoint" => DhanEndpointType::ALL[e].as_str(),
                "leg" => INPLACE_LEGS[l].as_str(),
            )
        })
    })
}

fn build_swap_total_counter() -> metrics::Counter {
    metrics::counter!(SWAP_TOTAL_METRIC)
}

fn build_inplace_change_table()
-> [[metrics::Counter; INPLACE_CHANGE_OUTCOMES.len()]; ENDPOINT_COUNT] {
    std::array::from_fn(|e| {
        std::array::from_fn(|o| {
            metrics::counter!(
                INPLACE_CHANGE_METRIC,
                "endpoint" => DhanEndpointType::ALL[e].as_str(),
                "outcome" => INPLACE_CHANGE_OUTCOMES[o],
            )
        })
    })
}

fn build_inplace_instruments_table() -> [[metrics::Counter; INPLACE_LEGS.len()]; ENDPOINT_COUNT] {
    std::array::from_fn(|e| {
        std::array::from_fn(|l| {
            metrics::counter!(
                INPLACE_INSTRUMENTS_METRIC,
                "endpoint" => DhanEndpointType::ALL[e].as_str(),
                "leg" => INPLACE_LEGS[l].as_str(),
            )
        })
    })
}

fn build_subscribe_dispatch_ms_table() -> [metrics::Gauge; ENDPOINT_COUNT] {
    std::array::from_fn(|e| {
        metrics::gauge!(
            SUBSCRIBE_DISPATCH_MS_METRIC,
            "endpoint" => DhanEndpointType::ALL[e].as_str(),
        )
    })
}

fn build_subscribe_dispatch_failed_table() -> [metrics::Counter; ENDPOINT_COUNT] {
    std::array::from_fn(|e| {
        metrics::counter!(
            SUBSCRIBE_DISPATCH_FAILED_METRIC,
            "endpoint" => DhanEndpointType::ALL[e].as_str(),
        )
    })
}

#[cfg(not(test))]
static SWAP_WIRE_MS: std::sync::OnceLock<
    [[metrics::Histogram; INPLACE_LEGS.len()]; ENDPOINT_COUNT],
> = std::sync::OnceLock::new();

#[cfg(not(test))]
static SWAP_TOTAL: std::sync::OnceLock<metrics::Counter> = std::sync::OnceLock::new();

#[cfg(not(test))]
static INPLACE_CHANGE: std::sync::OnceLock<
    [[metrics::Counter; INPLACE_CHANGE_OUTCOMES.len()]; ENDPOINT_COUNT],
> = std::sync::OnceLock::new();

#[cfg(not(test))]
static INPLACE_INSTRUMENTS: std::sync::OnceLock<
    [[metrics::Counter; INPLACE_LEGS.len()]; ENDPOINT_COUNT],
> = std::sync::OnceLock::new();

#[cfg(not(test))]
static SUBSCRIBE_DISPATCH_MS: std::sync::OnceLock<[metrics::Gauge; ENDPOINT_COUNT]> =
    std::sync::OnceLock::new();

#[cfg(not(test))]
static SUBSCRIBE_DISPATCH_FAILED: std::sync::OnceLock<[metrics::Counter; ENDPOINT_COUNT]> =
    std::sync::OnceLock::new();

#[inline]
pub(super) fn record_swap_wire_ms(endpoint: DhanEndpointType, leg: InPlaceLeg, elapsed: Duration) {
    let ms = elapsed.as_secs_f64() * 1000.0;
    #[cfg(not(test))]
    {
        let table = SWAP_WIRE_MS.get_or_init(build_swap_wire_ms_table);
        table[endpoint_index(endpoint)][leg_index(leg)].record(ms);
    }
    #[cfg(test)]
    {
        metrics::histogram!(
            SWAP_WIRE_MS_METRIC,
            "endpoint" => endpoint.as_str(),
            "leg" => leg.as_str(),
        )
        .record(ms);
    }
}

#[inline]
pub(super) fn inc_swap_total() {
    #[cfg(not(test))]
    {
        SWAP_TOTAL
            .get_or_init(build_swap_total_counter)
            .increment(1);
    }
    #[cfg(test)]
    {
        metrics::counter!(SWAP_TOTAL_METRIC).increment(1);
    }
}

#[inline]
pub(super) fn inc_inplace_change(endpoint: DhanEndpointType, outcome: &'static str) {
    #[cfg(not(test))]
    {
        if let Some(outcome_idx) = inplace_outcome_index(outcome) {
            let table = INPLACE_CHANGE.get_or_init(build_inplace_change_table);
            table[endpoint_index(endpoint)][outcome_idx].increment(1);
            return;
        }
        metrics::counter!(
            INPLACE_CHANGE_METRIC,
            "endpoint" => endpoint.as_str(),
            "outcome" => outcome,
        )
        .increment(1);
    }
    #[cfg(test)]
    {
        metrics::counter!(
            INPLACE_CHANGE_METRIC,
            "endpoint" => endpoint.as_str(),
            "outcome" => outcome,
        )
        .increment(1);
    }
}

#[inline]
pub(super) fn add_inplace_instruments(endpoint: DhanEndpointType, leg: InPlaceLeg, count: u64) {
    #[cfg(not(test))]
    {
        let table = INPLACE_INSTRUMENTS.get_or_init(build_inplace_instruments_table);
        table[endpoint_index(endpoint)][leg_index(leg)].increment(count);
    }
    #[cfg(test)]
    {
        metrics::counter!(
            INPLACE_INSTRUMENTS_METRIC,
            "endpoint" => endpoint.as_str(),
            "leg" => leg.as_str(),
        )
        .increment(count);
    }
}

#[inline]
pub(super) fn set_subscribe_dispatch_ms(endpoint: DhanEndpointType, ms: f64) {
    #[cfg(not(test))]
    {
        let table = SUBSCRIBE_DISPATCH_MS.get_or_init(build_subscribe_dispatch_ms_table);
        table[endpoint_index(endpoint)].set(ms);
    }
    #[cfg(test)]
    {
        metrics::gauge!(SUBSCRIBE_DISPATCH_MS_METRIC, "endpoint" => endpoint.as_str()).set(ms);
    }
}

#[inline]
pub(super) fn inc_subscribe_dispatch_failed(endpoint: DhanEndpointType) {
    #[cfg(not(test))]
    {
        let table = SUBSCRIBE_DISPATCH_FAILED.get_or_init(build_subscribe_dispatch_failed_table);
        table[endpoint_index(endpoint)].increment(1);
    }
    #[cfg(test)]
    {
        metrics::counter!(SUBSCRIBE_DISPATCH_FAILED_METRIC, "endpoint" => endpoint.as_str())
            .increment(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct SwapMetricRecorder {
        counters: Arc<Mutex<BTreeMap<String, u64>>>,
        gauges: Arc<Mutex<BTreeMap<String, f64>>>,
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
            if let Ok(mut m) = self.map.lock() {
                *m.entry(self.key.clone()).or_insert(0) += value;
            }
        }
        fn absolute(&self, value: u64) {
            if let Ok(mut m) = self.map.lock() {
                m.insert(self.key.clone(), value);
            }
        }
    }

    struct RecGauge {
        key: String,
        map: Arc<Mutex<BTreeMap<String, f64>>>,
    }
    impl metrics::GaugeFn for RecGauge {
        fn increment(&self, value: f64) {
            if let Ok(mut m) = self.map.lock() {
                *m.entry(self.key.clone()).or_insert(0.0) += value;
            }
        }
        fn decrement(&self, value: f64) {
            if let Ok(mut m) = self.map.lock() {
                *m.entry(self.key.clone()).or_insert(0.0) -= value;
            }
        }
        fn set(&self, value: f64) {
            if let Ok(mut m) = self.map.lock() {
                m.insert(self.key.clone(), value);
            }
        }
    }

    struct RecHistogram {
        key: String,
        map: Arc<Mutex<BTreeMap<String, Vec<f64>>>>,
    }
    impl metrics::HistogramFn for RecHistogram {
        fn record(&self, value: f64) {
            if let Ok(mut m) = self.map.lock() {
                m.entry(self.key.clone()).or_default().push(value);
            }
        }
    }

    impl metrics::Recorder for SwapMetricRecorder {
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
        fn register_gauge(&self, key: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
            metrics::Gauge::from_arc(Arc::new(RecGauge {
                key: render_key(key),
                map: Arc::clone(&self.gauges),
            }))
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
    fn test_wave50_swap_metrics_labels_and_ratchet() {
        // Verify index bijection with canonical const arrays.
        for endpoint in DhanEndpointType::ALL {
            assert_eq!(DhanEndpointType::ALL[endpoint_index(endpoint)], endpoint);
        }
        for leg in INPLACE_LEGS {
            assert_eq!(INPLACE_LEGS[leg_index(leg)], leg);
        }
        for (idx, outcome) in INPLACE_CHANGE_OUTCOMES.iter().enumerate() {
            assert_eq!(inplace_outcome_index(outcome), Some(idx), "{outcome}");
        }
        assert_eq!(inplace_outcome_index("unknown_outcome"), None);

        // 1. Dynamic test-mode helpers under a local recorder.
        let dynamic_rec = SwapMetricRecorder::default();
        metrics::with_local_recorder(&dynamic_rec, || {
            inc_swap_total();
            for endpoint in DhanEndpointType::ALL {
                for leg in INPLACE_LEGS {
                    record_swap_wire_ms(endpoint, leg, Duration::from_micros(12_500));
                    add_inplace_instruments(endpoint, leg, 7);
                }
                for outcome in INPLACE_CHANGE_OUTCOMES {
                    inc_inplace_change(endpoint, outcome);
                }
                set_subscribe_dispatch_ms(endpoint, 42.0);
                inc_subscribe_dispatch_failed(endpoint);
            }
        });

        // 2. Production OnceLock table builders produce byte-for-byte identical series.
        let table_rec = SwapMetricRecorder::default();
        metrics::with_local_recorder(&table_rec, || {
            let swap_wire_tbl = build_swap_wire_ms_table();
            let swap_total_ctr = build_swap_total_counter();
            let inplace_change_tbl = build_inplace_change_table();
            let inplace_inst_tbl = build_inplace_instruments_table();
            let dispatch_ms_tbl = build_subscribe_dispatch_ms_table();
            let dispatch_fail_tbl = build_subscribe_dispatch_failed_table();

            swap_total_ctr.increment(1);
            for endpoint in DhanEndpointType::ALL {
                let ei = endpoint_index(endpoint);
                for leg in INPLACE_LEGS {
                    let li = leg_index(leg);
                    swap_wire_tbl[ei][li].record(12.5);
                    inplace_inst_tbl[ei][li].increment(7);
                }
                for outcome in INPLACE_CHANGE_OUTCOMES {
                    let oi = inplace_outcome_index(outcome).expect("known outcome");
                    inplace_change_tbl[ei][oi].increment(1);
                }
                dispatch_ms_tbl[ei].set(42.0);
                dispatch_fail_tbl[ei].increment(1);
            }
        });

        let dyn_counters = dynamic_rec.counters.lock().expect("counters").clone();
        let tbl_counters = table_rec.counters.lock().expect("counters").clone();
        assert_eq!(dyn_counters, tbl_counters);

        let dyn_gauges = dynamic_rec.gauges.lock().expect("gauges").clone();
        let tbl_gauges = table_rec.gauges.lock().expect("gauges").clone();
        assert_eq!(dyn_gauges, tbl_gauges);

        let dyn_hists = dynamic_rec.histograms.lock().expect("histograms").clone();
        let tbl_hists = table_rec.histograms.lock().expect("histograms").clone();
        assert_eq!(dyn_hists, tbl_hists);

        // Spot-check exact Prometheus metric names & label tuples.
        assert_eq!(dyn_counters.get(SWAP_TOTAL_METRIC), Some(&1));
        for endpoint in DhanEndpointType::ALL {
            let ep = endpoint.as_str();
            assert_eq!(
                dyn_gauges.get(&format!("{SUBSCRIBE_DISPATCH_MS_METRIC},endpoint={ep}")),
                Some(&42.0)
            );
            assert_eq!(
                dyn_counters.get(&format!("{SUBSCRIBE_DISPATCH_FAILED_METRIC},endpoint={ep}")),
                Some(&1)
            );
            for leg in ["unsubscribe", "subscribe"] {
                assert_eq!(
                    dyn_hists.get(&format!("{SWAP_WIRE_MS_METRIC},endpoint={ep},leg={leg}")),
                    Some(&vec![12.5])
                );
                assert_eq!(
                    dyn_counters.get(&format!(
                        "{INPLACE_INSTRUMENTS_METRIC},endpoint={ep},leg={leg}"
                    )),
                    Some(&7)
                );
            }
            for outcome in INPLACE_CHANGE_OUTCOMES {
                assert_eq!(
                    dyn_counters.get(&format!(
                        "{INPLACE_CHANGE_METRIC},endpoint={ep},outcome={outcome}"
                    )),
                    Some(&1)
                );
            }
        }

        // 3. Structural ratchet on pool_supervisor.rs production half.
        let src = include_str!("../pool_supervisor.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
        for call in [
            "swap_metrics::inc_inplace_change(",
            "swap_metrics::add_inplace_instruments(",
            "swap_metrics::record_swap_wire_ms(",
            "swap_metrics::inc_swap_total()",
            "swap_metrics::set_subscribe_dispatch_ms(",
            "swap_metrics::inc_subscribe_dispatch_failed(",
            "metrics::counter!(SWAP_EMPTIED_SOCKET_METRIC).increment(1);",
        ] {
            assert!(
                prod.contains(call),
                "pool_supervisor.rs production half missing expected call: {call}"
            );
        }
    }
}
