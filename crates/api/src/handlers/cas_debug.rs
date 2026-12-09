//! Bearer-gated `GET /api/debug/cas` read-only snapshot of the Wave-19B
//! DhanHQ v2.6 Closing Auction Session (CAS) capture lane.
//!
//! O(1), zero SQL queries, zero locks, zero CloudWatch filters.

use axum::Json;
use serde::Serialize;

use tickvault_core::websocket::pool_supervisor::cas::{
    cas_abort_disconnect_code, cas_aborted_session_day,
};
use tickvault_storage::cas_persistence::{CasLiveSnapshot, cas_live_snapshot};

/// JSON payload returned by `GET /api/debug/cas`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CasDebugResponse {
    pub snapshot: CasLiveSnapshot,
    pub total_packets: u64,
    pub total_accounted_rows: u64,
    pub supervisor_breaker_804_day_ist: u32,
    pub supervisor_abort_disconnect_code: u16,
}

/// Builds the O(1) CAS debug payload from process-wide atomics.
#[must_use]
pub fn build_cas_debug_response(
    snapshot: CasLiveSnapshot,
    supervisor_breaker_804_day_ist: u32,
    supervisor_abort_disconnect_code: u16,
) -> CasDebugResponse {
    CasDebugResponse {
        total_packets: snapshot.total_packets(),
        total_accounted_rows: snapshot.total_accounted_rows(),
        snapshot,
        supervisor_breaker_804_day_ist,
        supervisor_abort_disconnect_code,
    }
}

/// `GET /api/debug/cas` — O(1) read-only snapshot of the CAS live capture lane.
pub async fn cas_debug() -> Json<CasDebugResponse> {
    Json(build_cas_debug_response(
        cas_live_snapshot(),
        cas_aborted_session_day(),
        cas_abort_disconnect_code(),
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
            rows_encoded: 1_250,
            rows_spilled: 5,
            rows_dropped_non_finite: 0,
            dlq_rescued: 2,
            last_packet_utc_secs: 1_796_724_000,
            last_security_id: 1333,
            last_iep_paise: 81_780,
        };
        let resp = build_cas_debug_response(snap, 20_261_208, 804);
        assert_eq!(resp.total_packets, 1_257);
        assert_eq!(resp.total_accounted_rows, 1_257);
        assert_eq!(resp.supervisor_breaker_804_day_ist, 20_261_208);
        assert_eq!(resp.supervisor_abort_disconnect_code, 804);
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
    }
}
