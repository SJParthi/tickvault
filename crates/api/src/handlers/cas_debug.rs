//! Bearer-gated `GET /api/debug/cas` read-only snapshot & O(1) ring search of
//! the Wave-19B / Wave-21 / Wave-22 DhanHQ v2.6 Closing Auction Session (CAS)
//! capture lane.
//!
//! O(1), zero SQL queries, zero locks, zero CloudWatch filters.
//! Supports optional query parameters `?security_id=<u64>&kind=<stock_cas|index_cas_id|index_cas_name>&limit=<1..=64>`
//! for instant sub-microsecond live CAS snapshot & anomaly debugging even when
//! QuestDB is unavailable.

use axum::Json;
use axum::extract::Query;
use axum::http::header;
use serde::{Deserialize, Serialize};

use tickvault_core::websocket::pool_supervisor::cas::{
    cas_abort_state, cas_overlay_live_len, socket0_continuous_len,
};
use tickvault_storage::cas_persistence::{
    CAS_RECENT_DROPS_RING_LEN, CAS_RECENT_RING_LEN, CasLiveSnapshot, CasRecentDropEntry,
    CasRecentEntry, cas_live_snapshot, cas_recent_drops, cas_recent_snapshots,
};
use tickvault_storage::ilp_table_gate::{
    EnsuredTables, GatedTable, live_write_gate_armed, table_unkeyable,
};

/// Canonical `?kind=` values accepted by `GET /api/debug/cas`.
const VALID_CAS_KINDS: [&str; 3] = ["stock_cas", "index_cas_id", "index_cas_name"];

/// Optional O(1) ring-filter query parameters for `GET /api/debug/cas`.
#[derive(Debug, Default, Deserialize)]
pub struct CasDebugQuery {
    pub security_id: Option<u64>,
    pub kind: Option<String>,
    pub limit: Option<usize>,
}

/// JSON payload returned by `GET /api/debug/cas`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CasDebugResponse {
    pub snapshot: CasLiveSnapshot,
    pub total_packets: u64,
    pub window_packets: u64,
    pub total_accounted_rows: u64,
    pub unsaved_rows: u64,
    pub total_rows_dropped: u64,
    pub last_packet_age_secs: Option<i64>,
    pub supervisor_breaker_804_day_ist: u32,
    pub supervisor_abort_disconnect_code: u16,
    pub supervisor_overlay_live_len: u64,
    pub socket0_continuous_len: u64,
    pub live_write_gate_armed: bool,
    pub cas_table_keyed: bool,
    pub cas_table_unkeyable: bool,
    pub kind_filter_valid: bool,
    pub recent_snapshots: Vec<CasRecentEntry>,
    pub recent_drops: Vec<CasRecentDropEntry>,
}

/// Normalizes an optional `?kind=` filter into `(canonical_filter, is_valid)`.
/// Empty/whitespace-only filters are treated as unfiltered (`(None, true)`).
#[must_use]
fn normalize_kind_filter(raw: Option<&str>) -> (Option<&'static str>, bool) {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, true);
    };
    for &valid in &VALID_CAS_KINDS {
        if trimmed.eq_ignore_ascii_case(valid) {
            return (Some(valid), true);
        }
    }
    (None, false)
}

/// Builds the O(1) CAS debug payload from process-wide atomics and lock-free rings.
#[must_use]
#[allow(clippy::too_many_arguments)] // APPROVED: pure builder for /api/debug/cas snapshot
pub fn build_cas_debug_response(
    snapshot: CasLiveSnapshot,
    now_utc_secs: i64,
    supervisor_breaker_804_day_ist: u32,
    supervisor_abort_disconnect_code: u16,
    supervisor_overlay_live_len: u64,
    socket0_continuous_len: u64,
    live_write_gate_armed: bool,
    cas_table_keyed: bool,
    cas_table_unkeyable: bool,
    kind_filter_valid: bool,
    recent_snapshots: Vec<CasRecentEntry>,
    recent_drops: Vec<CasRecentDropEntry>,
) -> CasDebugResponse {
    let last_packet_age_secs =
        if snapshot.last_packet_utc_secs > 0 && now_utc_secs >= snapshot.last_packet_utc_secs {
            Some(now_utc_secs - snapshot.last_packet_utc_secs)
        } else {
            None
        };
    let total_packets = snapshot.total_packets();
    let window_packets = total_packets.saturating_sub(snapshot.window_start_packets);
    let total_accounted_rows = snapshot.total_accounted_rows();
    let unsaved_rows = snapshot.unsaved_rows();
    CasDebugResponse {
        total_packets,
        window_packets,
        total_accounted_rows,
        unsaved_rows,
        total_rows_dropped: snapshot.total_rows_dropped(),
        last_packet_age_secs,
        snapshot,
        supervisor_breaker_804_day_ist,
        supervisor_abort_disconnect_code,
        supervisor_overlay_live_len,
        socket0_continuous_len,
        live_write_gate_armed,
        cas_table_keyed,
        cas_table_unkeyable,
        kind_filter_valid,
        recent_snapshots,
        recent_drops,
    }
}

/// `GET /api/debug/cas` — O(1) read-only snapshot & ring-search inspector of the CAS live capture lane.
pub async fn cas_debug(
    Query(params): Query<CasDebugQuery>,
) -> (
    [(header::HeaderName, &'static str); 1],
    Json<CasDebugResponse>,
) {
    let (aborted_day, abort_code) = cas_abort_state();
    let keyed = EnsuredTables::current().contains(GatedTable::CasSnapshots);
    let unkeyable = table_unkeyable(GatedTable::CasSnapshots);
    let limit = params
        .limit
        .unwrap_or(CAS_RECENT_RING_LEN)
        .min(CAS_RECENT_RING_LEN);
    let (kind_filter, kind_filter_valid) = normalize_kind_filter(params.kind.as_deref());
    let recent_snapshots = if kind_filter_valid {
        cas_recent_snapshots(params.security_id, kind_filter, limit)
    } else {
        Vec::new()
    };
    let drops_limit = params
        .limit
        .unwrap_or(CAS_RECENT_DROPS_RING_LEN)
        .min(CAS_RECENT_DROPS_RING_LEN);
    let recent_drops = cas_recent_drops(params.security_id, drops_limit);
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(build_cas_debug_response(
            cas_live_snapshot(),
            chrono::Utc::now().timestamp(),
            aborted_day,
            abort_code,
            cas_overlay_live_len(),
            socket0_continuous_len(),
            live_write_gate_armed(),
            keyed,
            unkeyable,
            kind_filter_valid,
            recent_snapshots,
            recent_drops,
        )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_cas_debug_response_sums_packets_derives_window_and_preserves_rings() {
        let snap = CasLiveSnapshot {
            enabled: true,
            window_active: true,
            overlay_subscribed: 400,
            cohort_universe_len: 869,
            cohort_fno_count: 224,
            cohort_truncated_count: 469,
            session_day_ist: 20_261_210,
            breaker_804_day_ist: 0,
            stock_packets: 1_200,
            index_id_packets: 45,
            index_name_packets: 12,
            ato_market_order_packets: 88,
            rows_staged: 1_257,
            rows_replay_staged: 0,
            rows_encoded: 1_248,
            rows_spilled: 5,
            rows_wal_deferred: 2,
            rows_dropped_non_finite: 1,
            rows_dropped_sid_width: 0,
            rows_dropped_non_positive_ts: 0,
            rows_dropped_invalid_wire: 2,
            rows_encode_failed: 0,
            non_finite_aux_fields: 3,
            dlq_rescued: 2,
            dlq_replayed: 2,
            dlq_on_disk_files: 0,
            dlq_on_disk_bytes: 0,
            dlq_corrupt_files: 0,
            dlq_corrupt_bytes: 0,
            held_spill_files: 0,
            held_spill_bytes: 0,
            window_start_packets: 100,
            last_packet_utc_secs: 1_796_724_000,
            last_security_id: 1333,
            last_iep_paise: 81_780,
            last_audit_day_ist: 20_261_210,
            last_audit_verdict: "ok",
        };
        let recent = vec![CasRecentEntry {
            seq: 1,
            kind: "stock_cas",
            segment: "NSE_EQ",
            security_id: 1333,
            contract: Some("HDFCBANK".to_string()),
            price_paise: 81_780,
            reference_price_paise: 81_500,
            buy_qty_at_iep: 5_000,
            sell_qty_at_iep: 4_900,
            imbalance_qty: -100,
            has_market_orders: true,
            ts_utc_secs: 1_796_724_000,
            index_name: String::new(),
        }];
        let drops = vec![CasRecentDropEntry {
            seq: 1,
            reason: "non_finite",
            segment: "NSE_EQ",
            security_id: 9999,
            ts_utc_secs: 1_796_724_001,
        }];
        let resp = build_cas_debug_response(
            snap,
            1_796_724_012,
            20_261_210,
            804,
            400,
            869,
            true,
            true,
            false,
            true,
            recent.clone(),
            drops.clone(),
        );
        assert_eq!(resp.total_packets, 1_257);
        assert_eq!(resp.window_packets, 1_157);
        assert_eq!(resp.total_accounted_rows, 1_257);
        assert_eq!(resp.unsaved_rows, 0);
        assert_eq!(resp.total_rows_dropped, 3);
        assert_eq!(resp.last_packet_age_secs, Some(12));
        assert_eq!(resp.supervisor_breaker_804_day_ist, 20_261_210);
        assert_eq!(resp.supervisor_abort_disconnect_code, 804);
        assert_eq!(resp.supervisor_overlay_live_len, 400);
        assert_eq!(resp.socket0_continuous_len, 869);
        assert!(resp.live_write_gate_armed);
        assert!(resp.cas_table_keyed);
        assert!(!resp.cas_table_unkeyable);
        assert!(resp.kind_filter_valid);
        assert_eq!(resp.recent_snapshots, recent);
        assert_eq!(resp.recent_drops, drops);
        assert_eq!(resp.snapshot, snap);

        // Backward NTP clock skew returns None instead of negative age.
        let skewed = build_cas_debug_response(
            snap,
            1_796_723_900,
            0,
            0,
            0,
            0,
            false,
            true,
            false,
            true,
            Vec::new(),
            Vec::new(),
        );
        assert_eq!(skewed.last_packet_age_secs, None);
    }

    #[tokio::test]
    async fn test_cas_debug_handler_returns_valid_json_with_query_filters() {
        let (headers, Json(resp)) = cas_debug(Query(CasDebugQuery {
            security_id: None,
            kind: Some(String::new()),
            limit: Some(10),
        }))
        .await;
        assert_eq!(headers, [(header::CACHE_CONTROL, "no-store")]);
        assert!(resp.kind_filter_valid);
        assert_eq!(resp.total_packets, resp.snapshot.total_packets());
        assert_eq!(
            resp.total_accounted_rows,
            resp.snapshot.total_accounted_rows()
        );
        assert_eq!(resp.total_rows_dropped, resp.snapshot.total_rows_dropped());
        assert!(resp.recent_snapshots.len() <= 10);
        assert!(resp.recent_drops.len() <= 10);

        // Wave-25 edge cases: limit=0, limit=usize::MAX, uppercase trimmed kind, invalid kind.
        let (_, Json(zero)) = cas_debug(Query(CasDebugQuery {
            security_id: None,
            kind: Some("  STOCK_CAS ".to_string()),
            limit: Some(0),
        }))
        .await;
        assert!(zero.kind_filter_valid);
        assert!(zero.recent_snapshots.is_empty());
        assert!(zero.recent_drops.is_empty());

        let (_, Json(maxed)) = cas_debug(Query(CasDebugQuery {
            security_id: None,
            kind: Some("Index_Cas_Name".to_string()),
            limit: Some(usize::MAX),
        }))
        .await;
        assert!(maxed.kind_filter_valid);
        assert!(maxed.recent_snapshots.len() <= CAS_RECENT_RING_LEN);
        assert!(maxed.recent_drops.len() <= CAS_RECENT_DROPS_RING_LEN);

        let (_, Json(invalid)) = cas_debug(Query(CasDebugQuery {
            security_id: None,
            kind: Some("typo_kind".to_string()),
            limit: Some(10),
        }))
        .await;
        assert!(!invalid.kind_filter_valid);
        assert!(invalid.recent_snapshots.is_empty());
    }
}
