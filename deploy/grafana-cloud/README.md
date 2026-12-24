# TickVault — Grafana Cloud operator dashboard (mobile, ₹0, zero box RAM)

One importable dashboard that shows **everything from your phone or laptop** — health
+ live ticks — by URL. It runs in **Grafana's cloud, NOT on your EC2**, so it uses
**no box RAM** and exposes **no public port**.

> Companion guide (account setup, datasource connection, read-only safety): [`docs/operator/mobile-dashboard-setup.md`](../../docs/operator/mobile-dashboard-setup.md).

## What it shows

| Section | Panels | Source |
|---|---|---|
| **Health at a glance** | Dhan live feed stack, alive WS sockets, last tick age, QuestDB disconnected, suspended WAL tables, token life, spill free bytes, daily P&L, boot completed, critical tick/WAL drops | CloudWatch `Tickvault/Prod` (60s EMF gauges + sparse `> 0` log filters) |
| **Zero-loss & persistence trends** | ticks dropped/spilled, depth drops/spills, WS socket park, persistence loss, seal-drain drops, spill replay quarantines, live universe fallbacks | CloudWatch `Tickvault/Prod` (sparse `> 0` log filters) |
| **Live ticks** | price rows stored today (new trades from `ticks` and repeat quotes from `tick_quotes`), latest 50 ticks | QuestDB (read-only `SELECT` via PDC) |
| **Closing auction (CAS)** | Panels 18–21: CAS snapshots stored today by `kind` (`stock_cas` / `index_cas_id` / `index_cas_name`), latest 50 CAS IEP/imbalance/depth/indicative-close snapshots, and daily SEBI 5-year `cas_session_audit` verdicts & DB cross-check | QuestDB `cas_snapshots` + `cas_session_audit` (read-only `SELECT` via PDC) |
| **Practice trades** | Panels 22–26: last step of each practice order today, today's fills with price, refusals by reason, the daily report light. Until practice trading is switched on for the first time its tables do not exist, and these panels show that error | QuestDB `live_order_events` + `live_fill_report_daily` (read-only `SELECT` via PDC) |
| **Paper profit after fees** | Panels 27–29: today's paper profit before fees, the fees, the profit after fees, and the same by contract | QuestDB `order_leg_pnl` (read-only `SELECT` via PDC) |

Every CloudWatch panel points at a **real metric the app already publishes** — verified against
[`deploy/aws/cloudwatch-agent.json`](../aws/cloudwatch-agent.json) (60s EMF gauges, pinned against
Rust emit sites by `emf_selector_producer_guard.rs`) and `deploy/aws/terraform/*.tf` (sparse
`> 0` `/tickvault/<env>/metrics` log metric filters, verified against Rust counter seeding by
`alarmed_counters_are_seeded_guard.rs` and checked against this JSON by
`grafana_dashboard_wiring.rs`) — nothing invented or retired.

## Import (one-time, ~1 min)

1. In Grafana Cloud: **Dashboards → New → Import**.
2. Upload [`tickvault-operator-dashboard.json`](./tickvault-operator-dashboard.json) (or paste its contents).
3. When prompted, pick your two datasources:
   - **CloudWatch (Tickvault/Prod)** — see mobile-dashboard-setup §3.2 (Assume Role, region `ap-south-1`, read-only).
   - **QuestDB (PostgreSQL via PDC)** — see §3.4 (Private Datasource Connect, host `localhost:8812`, DB `qdb`). *Install the PDC agent only after the box is stable.*
4. **Save** → bookmark the URL on your phone. Auto-refreshes every 30s, timezone IST.

> If the CloudWatch datasource isn't connected yet, Panels 2–10 show `"NO DATA (STALE)"` and
> Panel 11 shows `"0 (OK — sparse >0)"` (not an error) until you finish §3.2. Same for the QuestDB
> panels and §3.4. The dashboard imports fine either way; panels light up as each datasource connects.

## Honest envelope

- This is **view-only observability**. It cannot place orders and does not touch the
  O(1) tick hot path.
- QuestDB read access is **read-only by convention** (panels only `SELECT`, enforced by
  `grafana_dashboard_wiring.rs`). For a hard lock, see mobile-dashboard-setup §4 (SELECT-only proxy).
- CloudWatch EMF gauges publish at the agent's 60s interval, and sparse `> 0` drop/loss
  log filters emit datapoints only when a counter increments (healthy days show
  `0 (OK — sparse >0)` on Panel 11); the QuestDB tick panels are as fresh as the live writes.
