//! Bearer-gated `GET /api/debug/cas` read-only snapshot of the Wave-19B / Wave-21
//! DhanHQ v2.6 Closing Auction Session (CAS) capture lane.
//!
//! O(1), zero SQL queries, zero locks, zero CloudWatch filters.

use axum::Json;
use serde::Serialize;

use tickvault_core::websocket::pool_supervisor::cas::{cas_abort_state, cas_overlay_live_len};
use tickvault_storage::cas_persistence::{CasLiveSnapshot, cas_live_snapshot};
use tickvault_storage::ilp_table_gate::{EnsuredTables, GatedTable, table_unkeyable};

/// JSON payload returned by `GET /api/debug/cas`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CasDebugResponse {
    pub snapshot: CasLiveSnapshot,
    pub total_packets: u64,
    pub total_accounted_rows: u64,
    pub total_rows_dropped: u64,
    pub last_packet_age_secs: Option<i64>,
    pub supervisor_breaker_804_day_ist: u32,
    pub supervisor_abort_disconnect_code: u16,
    pub supervisor_overlay_live_len: u64,
    pub cas_table_keyed: bool,
    pub cas_table_unkeyable: bool,
}

/// Builds the O(1) CAS debug payload from process-wide atomics.
#[must_use]
pub fn build_cas_debug_response(
    snapshot: CasLiveSnapshot,
    now_utc_secs: i64,
    supervisor_breaker_804_day_ist: u32,
    supervisor_abort_disconnect_code: u16,
    supervisor_overlay_live_len: u64,
    cas_table_keyed: bool,
    cas_table_unkeyable: bool,
) -> CasDebugResponse {
    let last_packet_age_secs =
        if snapshot.last_packet_utc_secs > 0 && now_utc_secs >= snapshot.last_packet_utc_secs {
            Some(now_utc_secs - snapshot.last_packet_utc_secs)
        } else {
            None
        };
    CasDebugResponse {
        total_packets: snapshot.total_packets(),
        total_accounted_rows: snapshot.total_accounted_rows(),
        total_rows_dropped: snapshot.total_rows_dropped(),
        last_packet_age_secs,
        snapshot,
        supervisor_breaker_804_day_ist,
        supervisor_abort_disconnect_code,
        supervisor_overlay_live_len,
        cas_table_keyed,
        cas_table_unkeyable,
    }
}

/// `GET /api/debug/cas` — O(1) read-only snapshot of the CAS live capture lane.
pub async fn cas_debug() -> Json<CasDebugResponse> {
    let (aborted_day, abort_code) = cas_abort_state();
    let keyed = EnsuredTables::current().contains(GatedTable::CasSnapshots);
    let unkeyable = table_unkeyable(GatedTable::CasSnapshots);
    Json(build_cas_debug_response(
        cas_live_snapshot(),
        chrono::Utc::now().timestamp(),
        aborted_day,
        abort_code,
        cas_overlay_live_len(),
        keyed,
        unkeyable,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_cas_debug_response_sums_packets_and_preserves_breaker_day() {
        let snap = CasLiveSnapshot {
            enabled: true,
            window_active: true,
            overlay_subscribed: 218,
            session_day_ist: 20_261_208,
            breaker_804_day_ist: 0,
            stock_packets: 1_200,
            index_id_packets: 45,
            index_name_packets: 12,
            ato_market_order_packets: 88,
            rows_staged: 1_257,
            rows_encoded: 1_248,
            rows_spilled: 5,
            rows_wal_deferred: 2,
            rows_dropped_non_finite: 1,
            rows_dropped_sid_width: 0,
            rows_dropped_non_positive_ts: 0,
            rows_dropped_invalid_wire: 2,
            non_finite_aux_fields: 3,
            dlq_rescued: 2,
            dlq_on_disk_files: 1,
            dlq_on_disk_bytes: 512,
            held_spill_files: 0,
            held_spill_bytes: 0,
            window_start_packets: 0,
            last_packet_utc_secs: 1_796_724_000,
            last_security_id: 1333,
            last_iep_paise: 81_780,
        };
        let resp = build_cas_debug_response(snap, 1_796_724_012, 20_261_208, 804, 218, true, false);
        assert_eq!(resp.total_packets, 1_257);
        assert_eq!(resp.total_accounted_rows, 1_257);
        assert_eq!(resp.total_rows_dropped, 3);
        assert_eq!(resp.last_packet_age_secs, Some(12));
        assert_eq!(resp.supervisor_breaker_804_day_ist, 20_261_208);
        assert_eq!(resp.supervisor_abort_disconnect_code, 804);
        assert_eq!(resp.supervisor_overlay_live_len, 218);
        assert!(resp.cas_table_keyed);
        assert!(!resp.cas_table_unkeyable);
        assert_eq!(resp.snapshot, snap);
    }

    #[tokio::test]
    async fn test_cas_debug_handler_returns_valid_json() {
        let Json(resp) = cas_debug().await;
        assert_eq!(resp.total_packets, resp.snapshot.total_packets());
        assert_eq!(
            resp.total_accounted_rows,
            resp.snapshot.total_accounted_rows()
        );
        assert_eq!(resp.total_rows_dropped, resp.snapshot.total_rows_dropped());
    }
}
