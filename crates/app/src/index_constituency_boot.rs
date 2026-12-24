//! Process-global `index_constituency` boot prefix: ensures the table and opens
//! the `index_constituency_migration_gate` the daily universe writers await
//! before they append.
//!
//! PR-C3 (2026-07-14, operator retirement directive 2026-07-13 —
//! `websocket-connection-scope-lock.md` "2026-07-13 Amendment" §A/§B): the
//! lane-mapping half of this module died with the Dhan instrument-download
//! chain. The TABLE is retained (SEBI never-delete).
//!
//! ⚠ CHANGED 2026-12-24: this task used to run a one-shot, marker-gated
//! `TRUNCATE TABLE index_constituency` (the 2026-07 ts-pin migration, hence
//! the names below). It ran on this deployment long ago and would have run
//! again, erasing a never-delete table, whenever its local marker file was
//! missing or unreadable. It is REMOVED; nothing here deletes a row. The
//! main.rs spawn stays ordered before the universe rider (the source-order
//! ratchet below).

use tracing::{info, warn};

use tickvault_common::config::QuestDbConfig;
use tickvault_storage::index_constituency_persistence::{
    ensure_index_constituency_table, index_constituency_migration_gate,
};

/// Quiet QuestDB readiness probe attempts for the boot-prefix ts-pin
/// migration task (F13/F14 hardening, 2026-07-05). 12 × 5s = 60s bound —
/// deliberately NOT `wait_for_questdb_ready` (that fn emits BOOT-01/BOOT-02
/// pages reserved for the boot path; this is cold-path forensic-master work).
pub const TS_PIN_MIGRATION_READINESS_ATTEMPTS: u32 = 12;

/// Backoff between readiness probe attempts (seconds).
pub const TS_PIN_MIGRATION_READINESS_BACKOFF_SECS: u64 = 5;

/// Process-global boot prefix for `index_constituency` (F13 + F14 hardening,
/// 2026-07-05): probe QuestDB quietly, ensure the table, open the gate.
///
/// Spawned from `main()` BEFORE the universe rider, regardless of the feed
/// flags (it needs only the QuestDB config), so the gate opens within ~75 s at
/// worst, inside the rider's bounded wait, on EVERY boot mode. Degrade-safe:
/// the gate opens whether or not QuestDB answered.
// TEST-EXEMPT: network I/O orchestration (quiet probe + table ensure) — the ordering is pinned by the main.rs source-order ratchet below; the gate primitives are unit-tested in the storage crate; the probe-bound constants are unit-tested here.
pub async fn run_index_constituency_ts_pin_migration_at_boot(questdb: QuestDbConfig) {
    let probe_url = format!(
        "http://{}:{}/exec?query=SELECT%201",
        questdb.host, questdb.http_port
    );
    let mut ready = false;
    match tickvault_storage::http_client::shared_probe_client() {
        Ok(client) => {
            for attempt in 1..=TS_PIN_MIGRATION_READINESS_ATTEMPTS {
                match client.get(&probe_url).send().await {
                    Ok(resp) if resp.status().is_success() => {
                        ready = true;
                        break;
                    }
                    Ok(_) | Err(_) => {
                        if attempt < TS_PIN_MIGRATION_READINESS_ATTEMPTS {
                            tokio::time::sleep(std::time::Duration::from_secs(
                                TS_PIN_MIGRATION_READINESS_BACKOFF_SECS,
                            ))
                            .await;
                        }
                    }
                }
            }
        }
        Err(err) => {
            // HTTP-CLIENT-01 class — the probe client could not be built; the
            // ensure below builds its own client, so proceed.
            warn!(
                %err,
                "index_constituency boot prefix: probe client build failed — ensuring the \
                 table without a readiness probe"
            );
            ready = true; // unknown, not "down"
        }
    }
    if !ready {
        warn!(
            attempts = TS_PIN_MIGRATION_READINESS_ATTEMPTS,
            backoff_secs = TS_PIN_MIGRATION_READINESS_BACKOFF_SECS,
            "index_constituency boot prefix: QuestDB not ready within the quiet probe bound — \
             trying the table ensure once anyway; the writers' gate opens either way"
        );
    }
    ensure_index_constituency_table(&questdb).await;
    index_constituency_migration_gate().mark_complete();
    info!(
        questdb_ready = ready,
        "index_constituency boot prefix complete — the writers' gate is open"
    );
}

// PR-C3 (2026-07-14): the lane-mapping half (`OwnedConstituencyRow` +
// `build_index_constituency_rows` + `persist_index_constituency_mapping`)
// was deleted here — see the module doc. The defense-in-depth migration
// call it carried is superseded by the boot-prefix task above being the
// SOLE (and always-spawned) migration site.

#[cfg(test)]
mod tests {
    use super::*;

    // PR-C3 (2026-07-14): the mapping-half unit tests
    // (`build_index_constituency_rows_*` / `build_rows_*`) and the FIX-13a
    // in-module ordering ratchet (`ratchet_migration_runs_before_csv_fetch`)
    // retired with the deleted lane-mapping half — the boot-prefix task is
    // now the sole migration site, so there is no in-module CSV fetch to
    // order against. The F14 main.rs source-order ratchet + the F13 bound
    // pin SURVIVE below (the MigrationGate contract is unchanged).

    /// F14 ratchet (source-scan on main.rs — the now-retired `wal_reinject`
    /// ordering-ratchet pattern; that module was deleted 2026-07-17,
    /// evidence-audit Fix PR C),
    /// retuned 2026-07-15 (Groww live-feed deletion): the activation watcher
    /// died with the live lane; the surviving gate consumer is the
    /// `[groww_universe]` daily rider (persist_groww_instruments), so the
    /// process-global boot-prefix ts-pin migration task MUST still be spawned
    /// BEFORE the universe rider in `main()` source order — the rider's
    /// bounded 120s migration-gate wait depends on it.
    ///
    /// The rider this once named was the retired feed's; the surviving
    /// consumer of the same gate is the Dhan universe rider, so the ordering
    /// it pins is unchanged in substance.
    #[test]
    fn ratchet_ts_pin_migration_spawns_before_the_universe_rider() {
        let src = include_str!("main.rs");
        let migration = src
            .find("run_index_constituency_ts_pin_migration_at_boot(")
            .expect("the boot-prefix ts-pin migration spawn must exist in main.rs");
        let rider = src
            .find("spawn_dhan_universe_rider(")
            .expect("the daily universe rider spawn must exist in main.rs");
        assert!(
            migration < rider,
            "F13/F14 regression: the process-global ts-pin migration task must be \
             spawned BEFORE the daily universe rider in main.rs source order"
        );
    }

    /// F13 bound pin: the boot-prefix quiet probe (attempts × backoff) plus
    /// the bounded table ensure must fit inside the Groww writer's 120s
    /// migration-gate wait, or the gate wait becomes a guaranteed timeout on
    /// slow-QuestDB boots.
    #[test]
    fn test_ts_pin_readiness_constants_bound_inside_groww_gate_wait() {
        let probe_bound_secs = u64::from(TS_PIN_MIGRATION_READINESS_ATTEMPTS)
            * TS_PIN_MIGRATION_READINESS_BACKOFF_SECS;
        // 120 = CONSTITUENCY_MIGRATION_GATE_TIMEOUT_SECS in the core crate
        // (not importable here without a dep cycle); leave ≥ 30s headroom for
        // the table ensure's own bounded HTTP calls.
        assert!(
            probe_bound_secs + 30 <= 120,
            "quiet probe bound ({probe_bound_secs}s) + 30s ensure headroom must \
             fit inside the Groww writer's 120s migration-gate wait"
        );
    }
}
