# No REST Except Live Feed — Market-Data REST Lock (Operator Lock 2026-06-27)

> **⚠ LOCK INVERTED 2026-07-15 — NO live market-data feed exists (operator Q1, received directly in this
> session: *"remove the whole Groww live feed; keep only spot 1m and option chain for both brokers; go."*;
> approval Q2, typos preserved: *"go aehad approv ed dude"*):** with the Groww live WS retired (after the
> 2026-07-13 Dhan retirement), the §8 (Dhan) + §9 (Groww) scheduled-pull KEEP classes ARE the entire
> market-data surface — §1's "only the live-feed WebSocket carries market data" no longer names a running
> feed. The Groww master-CSV + token-read KEEP rows STAND (the watch set supplies the REST legs' identity;
> the SEBI master continuity keeps writing). The live-feed-AUTH KEEP class now serves only the REST stacks +
> the order-side channels (order/position live push is a separate, permanently-kept surface per the
> operator's 2026-07-15 order-side directive — recorded by the order-side session; see the cluster-A rule
> updates — market data = per-minute REST pull, order/position events = live push). GDF
> (`gdf-third-feed-scope-2026-07-13.md`) remains the only path to a future live market-data feed.

> **⚠ 2026-07-12 NOTE — BruteX cross-verify S3 read is a KEEP class:** per the operator's 2026-07-12 directive recorded verbatim in `groww-second-feed-scope-2026-06-19.md` §37, TickVault reads BruteX-produced backtest CSVs from OUR OWN S3 bucket (`s3://tv-prod-cold/crossverify/*`) via `aws-sdk-s3` GetObject/ListObjectsV2. That is an INTERNAL artifact transfer from our own infrastructure — the same class as the S3 cold-archive surface — NOT a market-data REST endpoint of Dhan or Groww. A new **KEEP** row is added to the §3 inventory below. This lock's ban on Dhan/Groww market-data REST pulls is UNCHANGED.
>
> **⚠ 2026-07-12 NOTE (SECOND same-day directive) — per-minute REST pipeline is a scheduled-pull KEEP class:** a SECOND 2026-07-12 operator directive (relayed verbatim via the coordinator session, quote preserved in §8.0 below) adds a narrow **scheduled-pull KEEP class**: the per-minute **spot-1m intraday fetch** (`POST /v2/charts/intraday`, interval `"1"`, exactly 3 IDX_I SIDs — NIFTY=13, BANKNIFTY=25, SENSEX=51) + the per-minute **option-chain fetch** (`POST /v2/optionchain` + `POST /v2/optionchain/expirylist`, the same 3 underlyings' current expiry, config-gated DEFAULT-OFF pending the first-live-boot entitlement probe) — **see the new §8**. Two new KEEP rows join the §3 inventory; the matching legacy REMOVE rows are annotated, never deleted. The ban on all OTHER market-data REST pulls is UNCHANGED.
>
> **⚠ 2026-07-13 NOTE — GROWW per-minute REST pipeline is a scheduled-pull KEEP class:** a 2026-07-13 operator directive (relayed verbatim via the coordinator session, quotes preserved in §9.0 below + `groww-second-feed-scope-2026-06-19.md` §38) extends the §8 scheduled-pull KEEP class to GROWW: the per-minute **spot-1m fetch** (`GET api.groww.in/v1/historical/candles`, `candle_interval="1minute"`, 3 Groww spot indices) + the per-minute **option-chain fetch** (`GET api.groww.in/v1/option-chain/...`, the same 3 underlyings' current expiry) + a bounded **per-contract 1m fetch** (same candles endpoint, `segment=FNO`, selected option contracts) — **see the new §9**. Two new KEEP rows join the §3 inventory. The ban on all OTHER market-data REST pulls (incl. any BULK Groww historical sweep) is UNCHANGED.
>
> **⚠ 2026-07-13 NOTE (THIRD same-period directive) — Dhan live WS retired; KEEP-row repurposing:** per the operator's 2026-07-13 retirement directive (verbatim in `websocket-connection-scope-lock.md`'s "2026-07-13 Amendment"), the Dhan LIVE-FEED half of §1's one-liner no longer exists — for Dhan, market data is now EXCLUSIVELY the §8 scheduled-pull KEEP class (spot-1m + option-chain + historical); the live-feed WS in §1 now means the GROWW feed (and, when its trial goes live, GDF per `gdf-third-feed-scope-2026-07-13.md`). Three §3 row effects: **(1) the Dhan "live-feed AUTH" KEEP rows (generateAccessToken / RenewToken / getIP-setIP) are KEPT with a repurposed rationale** — they now produce the token/gate for the Dhan REST stack (spot-1m/chain/historical) + the functional-dormant order-update WS inside `dhan_rest_stack`, no longer for a market-data WS; **(2) the Dhan Detailed CSV instrument-master KEEP row is RETIRED** (operator Q3: *"hereafter no Dhan instrument download/parsing — just direct hardcoded security IDs passed to spot 1m and option chain"*; the Phase B dependency map proved ZERO surviving consumers — the Groww watch build reads its OWN master CSV, never the Dhan one); **(3) the niftyindices NTM row and the Groww master CSV row are UNCHANGED** (their surviving consumer is the Groww watch build via its own hardened client). Row annotations below are edited in place per house style (rows annotated, never deleted).
>
> **⚠ 2026-07-14 NOTE — Groww ORDER-SIDE is a gated KEEP class (build authorized, live fire LOCKED):** a 2026-07-14 operator directive (verbatim in §10.0 below + `groww-second-feed-scope-2026-06-19.md` §39) authorizes BUILDING + INTEGRATING the Groww order-side (orders / smart orders / portfolio / margin / user, per `docs/groww-ref/16-orders-margins-portfolio.md`) **entirely behind a 4-gate live-fire lattice** — see the new **§10**. Order MUTATIONS stay hard-locked until a separate future dated live-orders enable; order-side READ-ONLY GETs are per-area config-gated DEFAULT-OFF + market-hours-only. Quote/LTP REST and bulk historical fetch stay BANNED (§1/§2/§33). Two-plus new KEEP-GATED rows join the §3 inventory; the ban on all OTHER market-data REST pulls is UNCHANGED.
>
> **Authority:** CLAUDE.md > `operator-charter-forever.md` §I > `daily-universe-scope-expansion-2026-05-27.md` §3 > `groww-second-feed-scope-2026-06-19.md` > this file > defaults.
> **Scope:** PERMANENT once confirmed. Every Phase. Every PR. Every future Claude/Cowork session. Applies to BOTH Dhan (feed #1) and Groww (feed #2).
> **Operator-locked:** 2026-06-27 (verbatim quote below).
> **Status:** **PENDING OPERATOR CONFIRMATION** of the market-data-only scope (§2). The companion plan `.claude/plans/active-plan-dual-feed-monday-open.md` (P0b) tracks this confirmation. Until confirmed, this file is the authoritative interpretation; no code PR may strip a REST call before the §2 scope is acknowledged.
> **Auto-load trigger:** Always loaded (path is in `.claude/rules/project/`).

---

## §0. The verbatim operator demand (preserve exactly, do not paraphrase)

**Quote (2026-06-27):**
> "As of now except live feed any rest urls should never ever be used anywhere in dhan or groww dude okay?"

---

## §1. The rule (one line)

**Only the live-feed WebSocket carries market data. ALL REST market-data pulls are FORBIDDEN for both Dhan and Groww — no REST prices, OHLCV, quotes, option-chain, or profile polling. Market data comes from the live WS stream and nowhere else.**

---

## §2. Honest hard-constraint — the allowed exceptions (NO HALLUCINATION)

A **literal** reading ("kill ALL REST") is self-contradictory: it would also kill the live-feed AUTH and the static instrument-master CSVs — and **without those the live feed cannot connect or map a single tick**, so the literal lock destroys the very feed it wants to keep. Therefore the only coherent interpretation is **market-data-only**, and TWO REST classes are EXPLICITLY KEPT as the structural prerequisites of the live feed:

| Kept REST class | Why it is NOT "market data" and MUST stay |
|---|---|
| **Live-feed AUTH** — Dhan `generateAccessToken` / `RenewToken` / static-IP gate. *(Groww's former `/v1/token` mint call was DELETED 2026-07-02 — the Groww token now arrives via a READ-ONLY SSM read of the bruteX-Lambda-minted `/tickvault/<env>/groww/access-token`; see `groww-shared-token-minter-2026-07-02.md`.)* | Produces the token the live WS needs to connect. No auth ⇒ no live feed at all. |
| **Static instrument-master CSVs** — Dhan Detailed CSV, niftyindices NTM list, Groww master CSV | Public, daily, STATIC reference files (not prices). They build the `security_id`↔instrument map + the Groww ISIN→token map. No master ⇒ arriving ticks cannot be mapped/subscribed. This matches `daily-universe-scope-expansion-2026-05-27.md` §3 which already REQUIRES the static Detailed CSV while BANNING per-segment REST + `/marketfeed/ltp` price pulls. |

**This lock is consistent with the prior daily-universe lock** — it only adds the removal of the remaining market-data REST endpoints (§3 REMOVE rows). It is scoped, pending operator confirmation, to **market-data pulls only**.

---

## §3. KEEP / REMOVE REST inventory

| Endpoint | File:line | Class | Verdict |
|---|---|---|---|
| `POST auth.dhan.co/.../generateAccessToken` | `constants.rs:1246` | Dhan AUTH — since 2026-07-13 serves the REST stack (§8 spot-1m/chain + historical) + the dormant order-update WS, not a market-data WS | **KEEP** (rationale repurposed 2026-07-13) |
| `GET /v2/RenewToken` | `auth/types.rs:353`, `constants.rs:1250` | Dhan AUTH — REST stack + dormant order-update WS (2026-07-13) | **KEEP** (rationale repurposed 2026-07-13) |
| `GET/PUT /v2/ip/getIP` `setIP` | `constants.rs:1017,1270,1279`; `main.rs:4417…` | Dhan STATIC-IP gate — order-API prerequisite (April 2026 mandate), kept for the REST stack + future order path | **KEEP** (rationale repurposed 2026-07-13) |
| `GET images.dhan.co/api-data/api-scrip-master-detailed.csv` | ~~`csv_downloader.rs:129,209`~~ | instrument-master (static ref) — WAS the Dhan-WS map source | **RETIRED 2026-07-13** (Dhan live WS retired — Q3: no Dhan instrument download/parsing at all; hardcoded SIDs feed the §8 pulls; the Groww watch build never consumed this CSV — Phase B map, Verified; downloader deleted in the Phase C PRs) |
| `GET niftyindices.com ind_niftytotalmarket_list.csv` | `instruments.rs:646`; `main.rs:1978,2667,6806` | constituents (static ref) — the MAP source | **KEEP** |
| ~~`POST api.groww.in/v1/token/api/access`~~ | ~~`groww/auth.rs`~~ | Groww live-feed AUTH | **REMOVED 2026-07-02** — superseded by the shared token-minter SSM read (`groww-shared-token-minter-2026-07-02.md`); TickVault never mints |
| `GET GROWW_INSTRUMENT_CSV_URL` | `constants.rs:612`; `instruments.rs:639` | Groww master (static ref) — the MAP source | **KEEP** |
| `POST api.groww.in/v1/api/apex/v1/socket/token/create/` (per-session socket-token mint) | `constants.rs` (`GROWW_SOCKET_TOKEN_URL`); `feed/groww/native/socket_token.rs` | Groww live-feed AUTH — mints the per-session NATS user JWT from the SSM-read access token (NOT an access-token mint; the shared-minter lock 2026-07-02 is untouched). Recorded 2026-07-04 with the native-shadow-client authorization (`groww-second-feed-scope-2026-06-19.md` §35); the Python sidecar's SDK already makes this exact call | **RETIRED 2026-07-15** (was KEEP, added 2026-07-04) — the sole caller (the native shadow client's socket-token mint) was deleted with the Groww live feed; `GROWW_SOCKET_TOKEN_URL` deleted from constants.rs the same day. Row kept as history |
| `POST /v2/charts/intraday` (1m cross-verify) | `cross_verify_1m_boot.rs:283`; `constants.rs:1255` | MARKET-DATA pull | **REMOVE** (historical uses removed; the narrow §8 scheduled-pull use was re-authorized 2026-07-12) |
| `POST /v2/charts/historical` (prev-day OHLCV) | `prev_day_ohlcv_boot.rs:120`; `constants.rs:1259` | MARKET-DATA pull | **REMOVE** |
| `GET /v2/profile` (REST canary + mid-session watchdog) | `rest_canary_boot.rs:170`; `mid_session_watchdog.rs:30` | MARKET-DATA-adjacent poll | **REMOVE** (canary + watchdog) |
| `GET /v2/profile` (token_manager validity check) | `token_manager.rs:466` | AUTH-adjacent | **operator ruling** — auth-adjacent, not a price pull |
| `POST /v2/marketfeed/quote` / `/marketfeed/ltp` (open-price fallback) | `open_price_rest_fallback.rs:136`; `open_price_source.rs:48` | MARKET-DATA pull | **REMOVE** |
| `POST /v2/optionchain` (option-chain cache) | ~~`option_chain_cache_loader.rs`~~ | MARKET-DATA pull | **REMOVED 2026-06-28** (entire option_chain subsystem deleted per operator directive; historical uses removed — the narrow §8 scheduled-pull use was re-authorized 2026-07-12) |
| `GET /v2/positions` (orphan-position watchdog) | `orphan_position_watchdog_boot.rs:8` | TRADING (not market-data, not live-feed) | **operator ruling** — trading-adjacent, not a price pull |
| `aws-sdk-s3` GetObject/ListObjectsV2 on `s3://tv-prod-cold/crossverify/*` (BruteX cross-verify CSVs) | future `crates/app/src/brutex_crossverify_boot.rs` (code lands in the §37 follow-up PR) | internal artifact transfer from OUR OWN infrastructure (BruteX-produced CSVs in our own bucket) — NOT a market-data REST endpoint of Dhan or Groww | **KEEP** (added 2026-07-12) — authorized by the 2026-07-12 operator quote recorded in `groww-second-feed-scope-2026-06-19.md` §37 |
| `POST /v2/charts/intraday` (per-minute spot-1m scheduled pull, 3 IDX_I SIDs — §8) | future `crates/app/src/spot_1m_rest_boot.rs` + `crates/storage/src/spot_1m_rest_persistence.rs` (code lands in the §8 follow-up PR) | scheduled-pull market-data KEEP class (§8) — interval `"1"`, NIFTY=13 / BANKNIFTY=25 / SENSEX=51 spot ONLY, once per minute in-session, writes ONLY the new `spot_1m_rest` table | **KEEP** (added 2026-07-12 — §8) |
| `POST /v2/optionchain` + `POST /v2/optionchain/expirylist` (per-minute chain, config-gated — §8) | future `crates/app/src/option_chain_1m_boot.rs` + `crates/storage/src/option_chain_1m_persistence.rs` (code lands in the §8 follow-up PR) | scheduled-pull market-data KEEP class (§8) — 3 underlyings' CURRENT expiry, sequenced after the spot fetch, writes ONLY the new `option_chain_1m` table | **KEEP** (added 2026-07-12 — §8; DEFAULT-OFF pending the first-live-boot entitlement probe) |
| `GET api.groww.in/v1/historical/candles` (per-minute scheduled pull — 3 Groww spot indices + bounded selected option contracts; §9) | future `crates/app/src/groww_spot_1m_boot.rs` + `crates/app/src/groww_contract_1m_boot.rs` + `crates/storage/src/option_contract_1m_rest_persistence.rs` (code lands in the §9 follow-up PRs) | scheduled-pull market-data KEEP class (§9) — `candle_interval="1minute"`, day-granular window + client-side target-minute filter, once per minute in-session; writes ONLY `spot_1m_rest` (feed='groww') / the new `option_contract_1m_rest` table (never `ticks`/`candles_*`) | **KEEP** (added 2026-07-13 — §9) |
| `GET api.groww.in/v1/option-chain/exchange/{e}/underlying/{u}?expiry_date=...` (per-minute scheduled pull, 3 underlyings current expiry; §9) | future `crates/app/src/groww_option_chain_1m_boot.rs` (code lands in the §9 follow-up PRs) | scheduled-pull market-data KEEP class (§9) — CURRENT expiry from the already-ingested Groww instruments CSV, sequenced after the Groww spot fetch; writes ONLY `option_chain_1m` (feed='groww') (never `ticks`/`candles_*`) | **KEEP** (added 2026-07-13 — §9; DEFAULT-OFF pending first-live-session verification) |
| `POST /v1/order/create` · `/modify` · `/cancel` · `/v1/order-advance/*` (Groww order mutations) | future `crates/trading/src/oms/groww/{api_client,smart_orders}.rs` (feature `groww_orders`) | order MUTATION (behind the 4-gate live-fire lattice) | **KEEP-GATED** (added 2026-07-14 — §10; operator-live-orders-enable-ONLY, `GROWW_ORDER_LIVE_FIRE` false) |
| `GET /v1/order/{list,detail,status,status/reference,trades}` · `/v1/positions/*` · `/v1/holdings/user` · `/v1/margins/detail/*` · `/v1/user/detail` (Groww order-side reads) | future `crates/trading/src/oms/groww/{api_client,portfolio,margin,user}.rs` (feature `groww_orders`) | order-side READ (config-gated + market-hours-only) | **KEEP-GATED** (added 2026-07-14 — §10; per-area `[groww_orders]` flags DEFAULT-OFF) |
| Groww order/position-update WS (`subscribe_*_order_updates` / `subscribe_fno_position_updates`) on the existing feed connection | future `crates/trading/src/oms/groww/*` (feature `groww_orders`) | order/position update stream (no new connection) | **KEEP-GATED** (added 2026-07-14 — §10; gated with the order-side) |

**What removing the REMOVE rows costs (honest, fail-soft):** prev-day `*_pct_from_prev_day` columns read 0 (already boot-never-blocks); the 15:31 IST 1m cross-verify (the only OHLCV parity signal) goes away; REST canary + mid-session profile watchdog go away (lose early "REST died" detection); open-price fallback + option-chain cache go away. **The live feed, dedup, and mapping all keep working — nothing in the hot path or the master build breaks.**

---

## §4. What a PR that violates this lock looks like (REJECT)

- Adds or re-introduces ANY REST call that fetches PRICES / OHLCV / QUOTES / option-chain for Dhan or Groww.
- Removes a **KEEP** row (live-feed AUTH or a static instrument-master/constituent CSV) in the name of "no REST" — that breaks the feed (boot HALTS at universe build, or no token ⇒ WS can't connect).
- Strips a REST endpoint BEFORE the operator has confirmed the §2 market-data-only scope (this file is still PENDING confirmation).
- Re-adds `/v2/charts/intraday`, `/v2/charts/historical`, `/v2/marketfeed/*`, `/v2/optionchain`, or the `/v2/profile` canary/watchdog as a market-data source.
- Routes a `/v2/positions` or token-manager `/v2/profile` change without the operator ruling noted in §3.

Any such PR MUST be rejected in review even if the operator approves verbally — the operator must update this rule file FIRST with a dated quote, only then can the PR land.

---

## §5. Auto-driver / Insta-reel explanation

> Sir, imagine the juice shop. The LIVE board on the wall shouts today's fruit prices every second — that is the only place prices come from. The new rule: stop phoning the supplier to ASK "what's the price of mango right now?" — no more price phone-calls, for Dhan OR Groww. BUT two phone-calls stay: (1) the call that gets the shop KEY to open in the morning (auth), and (2) the call for the printed list of WHICH fruits exist today (the static master list). Without the key the shop never opens; without the fruit list nobody knows which price belongs to which fruit. Those two are not "asking prices" — they are how the live board turns on at all. Everything else — the price-asking phone-calls — stop.

---

## §6. Trigger / auto-load

Always loaded. Activates on any session that:
- Edits `crates/common/src/constants.rs` (any Dhan/Groww REST URL constant)
- Edits any file under `crates/core/src/historical/`, `crates/core/src/option_chain/`, or any `*_rest_*` / `*_canary_*` / `*_watchdog_*` boot module
- Edits `crates/app/src/cross_verify_1m_boot.rs`, `prev_day_ohlcv_boot.rs`, `rest_canary_boot.rs`, `mid_session_watchdog.rs`, `open_price_rest_fallback.rs`, `option_chain_cache_loader.rs`
- Edits `crates/app/src/spot_1m_rest_boot.rs`, `crates/app/src/option_chain_1m_boot.rs`, `crates/storage/src/spot_1m_rest_persistence.rs`, `crates/storage/src/option_chain_1m_persistence.rs` (the §8 scheduled-pull modules)
- Edits `crates/app/src/groww_spot_1m_boot.rs`, `crates/app/src/groww_option_chain_1m_boot.rs`, `crates/app/src/groww_contract_1m_boot.rs`, `crates/storage/src/option_contract_1m_rest_persistence.rs` (the §9 scheduled-pull modules)
- Adds any new REST call to `api.dhan.co`, `api.groww.in`, or any market-data host
- Any file containing `charts/intraday`, `charts/historical`, `marketfeed/ltp`, `marketfeed/quote`, `optionchain`, `/v2/profile`, `generateAccessToken`, `RenewToken`, `api-scrip-master`, `niftyindices`, `GROWW_INSTRUMENT_CSV_URL`, `/v1/token`, `spot_1m_rest`, `option_chain_1m`, `v1/historical/candles`, `v1/option-chain`, `groww_spot_1m`, `groww_option_chain_1m`, `option_contract_1m_rest`, `v1/order/`, `order-advance`, `margins/detail`, `holdings/user`, `positions/user`, `v1/user/detail`, `groww_orders`, `GROWW_ORDER_LIVE_FIRE`, `oms/groww`, `broker_order_events`

---

# §8. Per-minute REST pipeline — scheduled-pull KEEP class (operator authorization 2026-07-12)

## §8.0 The verbatim operator demand (preserve exactly, do not paraphrase)

**Quote (2026-07-12, relayed verbatim via the coordinator session — typos preserved):**
> "nifty bank nifty and sensex... precisely at each and every minute close we need to fetch the one minute candle and we need to define a new table for this... let the websocket live feed generate but... based on every minute close precise close within a second... we can pull the nifty banknifty and sensex spot in a second... one min ohlcv... this is only for spot... once it is fetched successfully just save it in a new table... meanwhile for option chain also at the time of day start fetch all the [expiry] dates and at the precise time when it fetched the spot indices data then instantly in the second pull option chain also [with the] rate limiter also... so that... we have the entire options chain data of current expiry of entire nifty banknifty and sensex"

**Same-day operator additions (2026-07-12):**
1. **Sequencing** — the spot fetch fires FIRST at each minute close (~1s after the boundary); the option-chain fetch follows immediately after in the next available seconds (SEQUENCED, not simultaneous).
2. **Rate limit re-verified** — the option-chain limit was checked against the live Dhan docs on 2026-07-12 and is UNCHANGED: **1 unique request per 3 seconds**, with multiple DIFFERENT underlyings/expiries allowed concurrently inside the window (the v2.5 enhancement); Data-API budget 5/sec + 100,000/day unchanged.

## §8.1 The grant — one paragraph

Two narrowly-scoped, SCHEDULED market-data REST pulls join the KEEP set: (a) a **per-minute spot-1m fetch** — at each minute close during the NSE session, `POST /v2/charts/intraday` (interval `"1"`) for exactly THREE IDX_I spot SIDs (NIFTY=13, BANKNIFTY=25, SENSEX=51), persisting the just-closed official 1-minute OHLCV into the NEW `spot_1m_rest` QuestDB table (DEDUP UPSERT KEYS `(ts, security_id, exchange_segment, feed)` per I-P1-11 + feed-in-key); and (b) a **per-minute option-chain fetch** — one day-start `POST /v2/optionchain/expirylist` per underlying, then per minute (sequenced AFTER the spot fetch) `POST /v2/optionchain` for the same 3 underlyings' CURRENT expiry, persisting per-minute per-strike per-leg rows into the NEW `option_chain_1m` table. Both are COLD-PATH scheduled tasks in the app crate — never the tick hot path; the WebSocket candle pipeline is untouched; the 2-WS lock is untouched. Total request volume ≈ 6-9 requests/minute in-session (3 intraday + 3 optionchain + retries), trivially inside the Data-API 5/sec + 100K/day budget and the 1-unique-per-3s chain rule (3 DISTINCT underlyings may go concurrently).

## §8.2 The two KEEP endpoints — exact scope

| Endpoint | Scope (LOCKED) | Cadence | Destination table | Gate |
|---|---|---|---|---|
| `POST /v2/charts/intraday` (interval `"1"`) | 3 IDX_I spot SIDs ONLY: NIFTY=13, BANKNIFTY=25, SENSEX=51 | once per minute close, [09:15, 15:30) IST trading days | `spot_1m_rest` ONLY (never `ticks`/`candles_*`/`historical_candles`) | `[spot_1m_rest]` config; enabled in base.toml, serde default OFF |
| `POST /v2/optionchain` + `POST /v2/optionchain/expirylist` | the SAME 3 underlyings, CURRENT (nearest) expiry only; expirylist once at day start | chain once per minute, SEQUENCED after the spot fetch; 1 unique req/3s honored (3 distinct underlyings concurrent); `client-id` header required | `option_chain_1m` ONLY | `[option_chain_1m]` config — shipped **DEFAULT-OFF** pending the first-live-boot entitlement probe; **flipped ON 2026-07-13 after the probe PASSED live (§8.7)** |

## §8.3 Probe outcome (2026-07-12, recorded honestly)

The option-chain entitlement (absent June 2026 — the DH-902/806 class that got the old subsystem deleted 2026-06-28) is **UNPROBEABLE from the development sandbox**: `dhan.co` egress is 403-blocked at the proxy AND no minted access token exists in SSM (only client-id/client-secret/totp-secret; minting from the sandbox would invalidate the live prod token per `authentication.md` rule 5). Therefore the chain half ships **config-gated DEFAULT-OFF** with a **first-live-boot entitlement probe** (one bounded `POST /v2/optionchain/expirylist` call) that reports the verdict via Telegram; only then does the operator enable it per config. The spot half is INDEPENDENT and is NEVER blocked by the chain half.

## §8.4 Honest envelope (mandatory per operator-charter §F)

- **Just-closed-minute availability is UNDOCUMENTED and UNVERIFIED-LIVE** — how fast Dhan's intraday endpoint surfaces the minute that closed 1 second ago is unknown until the first live session. The fetcher does bounded in-minute retries and MEASURES the close-to-data latency with a histogram — a slow/empty response is loud (typed ErrorCode + counter), never a false-OK.
- The chain entitlement is UNPROVEN until the live boot probe (§8.3); the chain half stays OFF until proven + operator-enabled.
- Disk envelope (honest): `option_chain_1m` ≈ ~337K rows ≈ ~70 MB/day at ~150 strikes ≈ ~6.3 GB/90d (~21% of the 30 GB EBS — *2026-07-19 correction: live root verified 30 GiB by `describe-volumes`; the 2026-07-13 approved 30→50 grow was recorded but never physically applied — see `daily-universe-scope-expansion-2026-05-27.md` §7; this line read "50 GB since 2026-07-13" until 2026-07-19. Same-day ruling (Quote 9): 30 GB formally ACCEPTED, the grow CANCELLED*) — retention/partition-manager registration is a flagged follow-up in the code PRs; `spot_1m_rest` is trivial (~1,125 rows/day).
- Cold-path only; zero hot-path involvement; zero new WebSocket; §28 indicators/strategies boundary untouched; token via the existing TokenManager (never logged).

## §8.5 What a PR that violates this grant looks like (REJECT)

- Extends either endpoint to ANY other SID, underlying, segment, expiry set, or timeframe (a 4th index, stocks, non-current expiries, interval ≠ "1") without a fresh dated operator quote HERE first.
- Writes either fetch's output to `ticks`, `candles_*`, `historical_candles`, or any table other than `spot_1m_rest` / `option_chain_1m` (live-feed purity).
- Involves the tick hot path, the WS read loops, or any per-tick code in the scheduled fetch (cold-path only).
- Wires either table into strategy/indicator/risk paths (§28 boundary of `daily-universe-scope-expansion-2026-05-27.md`).
- Converts the per-minute schedule to unbounded/tighter polling, or exceeds the 1-unique-per-3s chain rule / Data-API 5-per-sec budget.
- Ships `[option_chain_1m]` DEFAULT-ON before the entitlement is proven live AND a fresh dated operator quote is recorded here.
- Re-adds any OTHER §3 REMOVE-row endpoint under cover of this grant.

Any such PR MUST be rejected in review even if the operator approves verbally — the operator must update this §8 FIRST with a dated quote.

## §8.6 Auto-driver / Insta-reel explanation

> Sir, the juice shop's LIVE price board keeps shouting as before — nothing changes there. NEW: once every minute, exactly when the minute hand ticks, the boy makes ONE quick phone call to the supplier for the OFFICIAL last-minute price card of just the 3 big baskets (NIFTY, BANKNIFTY, SENSEX) and files it in a brand-new drawer. Right after that call, he makes a second call for the option-coupon price sheet of the same 3 baskets — but that second phone stays UNPLUGGED until we confirm the supplier will actually answer it (last time they refused). Six-ish short calls a minute, filed in two new drawers, never touching the live board or the old drawers.

## §8.7 — 2026-07-13: entitlement probe PASSED live → `[option_chain_1m].enabled` flips to true (dated note) + spot window hotfix recorded

**Entitlement evidence (Verified, CloudWatch `/tickvault/prod/app`, quoted verbatim):** the first live boot's entitlement probe PASSED at **08:31:49 IST on 2026-07-13** —
> `"option_chain_1m: entitlement probe PASSED — chain data is available; pipeline stays OFF until the config is flipped (the Telegram body carries the plain-English action; the exact key lives HERE)","symbol":"NIFTY","expiries":18,"config_key":"[option_chain_1m].enabled"`

— i.e. `POST /v2/optionchain/expirylist` answered for the granted underlyings (18 expiries returned for NIFTY; the chain data plan is entitled).

**Authorization (VERBATIM, relayed via the coordinator session, 2026-07-13):**
> "flip [option_chain_1m] enabled=true — the boot entitlement probe PASSED this morning (08:31:49, 'chain data is available'), and the operator's standing directive demands the chain live; make sure the chain still fires via the 2.5s fallback when the spot fetch fails so one broken leg never silences the other"

Per that relayed directive (rooted in the operator's standing 2026-07-12 §8.0 grant — chain data live once entitled), and with the entitlement now PROVEN LIVE above, `config/base.toml [option_chain_1m].enabled` flips `false → true` (PR carrying this note). The 2.5 s fallback demand in the quote is VERIFIED, not assumed: the spot leg publishes its minute-done signal unconditionally after every fire (success or failure — pinned by `option_chain_1m_wiring_guard`), and the chain's `test_wait_until_chain_fire_signal_wakes_early_and_fallback_bounds` arms (a)–(e) prove the no-receiver / stale-signal / dropped-sender / pre-satisfied cases all bound to the fallback timer — one broken leg never silences the other. This satisfies the §8.5 REJECT row ("Ships `[option_chain_1m]` DEFAULT-ON before the entitlement is proven live AND a fresh dated operator quote is recorded here") — both conditions are now met and recorded HERE first, in the same PR as the flip. The serde DEFAULT stays OFF (fail-safe: an absent section still means disabled); `probe_and_report` stays true (inert while enabled; the automatic fallback canary on any rollback). Everything else in §8.2's scope table — 3 underlyings, current expiry only, per-minute cadence, `option_chain_1m` table only — is UNCHANGED.

**Same-day spot-window hotfix (recorded for §8.2 accuracy):** the spot half's FIRST live session (2026-07-13) failed every minute (`SPOT1M-01`, `ok=0/errors=0/empty=3` from 09:16 IST — Dhan answered `2xx` without the target candle) because the fetcher used a same-date `[minute open, open+60s]` request window, a shape never live-proven. The fix (same PR) switches each per-minute fire to the ONLY live-proven window shape — day-granular `fromDate = D 00:00:00, toDate = D+1 00:00:00` (the exact body the 15:31 cross-verify + prev-day fetchers use) — with client-side filtering to the exact minute, plus a previous-minute backfill on every fire AND one bounded post-session sweep (~15:33:30 IST since the same-day 429-coordination follow-up — it clears the 15:31–15:33 cross-verify 429 burst window) that repairs any session minute still missing above the per-SID persisted watermark (DEDUP-idempotent re-appends; the sweep is what gives the final 15:29 candle a repair path). Cadence, SIDs, table, and budget are UNCHANGED (still 3 requests per minute close; a full-day body is ~20 KB, far inside the 2 MiB cap and the Data-API budget) — this is a request-SHAPE correction inside the existing §8 grant, not a scope change.

**2026-07-14 pacing pointer:** the §8 legs (spot-1m + option-chain, incl. ladder/sweep/probes) now pass through the shared self-tuning Dhan Data-API rate limiter (3 rps cap, 2 rps floor — operator pacing directive 2026-07-14; design + honesty envelope in `rest-1m-pipeline-error-codes.md` §2f); the §8 grant's scope, cadence, tables and budgets are UNCHANGED.

---

# §9. Groww per-minute REST pipeline — scheduled-pull KEEP class (operator authorization 2026-07-13)

> **⚠ §9 IS RETIRED 2026-08-21 — the entire Groww REST pipeline is REMOVED by operator
> directive.** Verbatim: *"Dude along with all these see clealry note whqtber is entirely
> related to groww feed remove everything entilrey dude okay? Do you understand what I'm
> asking dude"*. Full dated authorization + REJECT list:
> `websocket-connection-scope-lock.md` §"2026-08-21 (THIRD quote of the day)". Effects:
> every §9 KEEP row (the Groww spot-1m candles pull, the Groww option-chain pull, the
> bounded per-contract 1m pull) moves KEEP → **REMOVED**, and the matching §3 inventory
> rows are annotated rather than deleted, per house convention. The §10 Groww ORDER-SIDE
> KEEP-GATED rows are RETIRED with them (the gates never opened; no live Groww order was
> ever placed). **§8 — the DHAN spot-1m + option-chain KEEP class — is UNTOUCHED and
> still binds**, as does §11's re-assertion that those two Dhan legs are enabled classes.
> The §1/§2 market-data-REST ban is otherwise unchanged, and the shared tables
> (`spot_1m_rest`, `option_chain_1m`, `rest_fetch_audit`) survive as Dhan-only writers —
> they are feed-generic by design and the `feed` column stays in every DEDUP key so the
> historical `feed='groww'` rows remain readable. Sections below are retained as
> historical audit; where they conflict with this banner, the banner wins.

## §9.0 The verbatim operator demand (preserve exactly, do not paraphrase — typos included)

**Quote 1 (2026-07-13, the directive — relayed verbatim via the coordinator session):**
> "can we implement the same Groww one min fetch which is precisely very similar to the same Dhan — REST api pull ohlcv entirely and even then instantly option chain api also... for Groww live feed and now we planned to add this live REST which is very similar to Dhan. That's it."

**Quote 2 (2026-07-13, latency visibility):**
> "always clearly note within a second — or within how many seconds precisely — we are fetching this live real OHLCV, along with the option chain API."

(Full authorization record incl. the verbatim-intent fill-model context lives in
`groww-second-feed-scope-2026-06-19.md` §38 — the §33 partial-supersession edit this lock's
§4 protocol requires.)

## §9.1 The grant — one paragraph

The §8 scheduled-pull KEEP class extends to GROWW, same shape: (a) a **per-minute spot-1m
fetch** — at each in-session minute close, `GET https://api.groww.in/v1/historical/candles`
(`candle_interval="1minute"`) for the 3 Groww spot indices (`NSE-NIFTY`, `NSE-BANKNIFTY`
segment CASH exchange NSE; `BSE-SENSEX` segment CASH exchange BSE), one DAY-granular
`start_time`/`end_time` window per fire with client-side target-minute filtering (the
Dhan-#1499 lesson baked in from day one), persisting into the EXISTING `spot_1m_rest` table
tagged `feed='groww'` (feed already in the DEDUP key); (b) a **per-minute option-chain
fetch** — `GET /v1/option-chain/exchange/{e}/underlying/{u}?expiry_date=...` for the SAME 3
underlyings' CURRENT expiry (resolved from the already-ingested daily Groww instruments CSV
— no new expiry endpoint, zero rate cost), sequenced after the Groww spot leg, persisting
into the EXISTING `option_chain_1m` table tagged `feed='groww'`; (c) a bounded
**per-contract 1m fetch** — the same candles endpoint with `segment=FNO` for a capped
selected set of active option contracts (the fill-model leg), persisting into ONE new
`option_contract_1m_rest` table with `feed` in its DEDUP key. All three are COLD-PATH
scheduled tasks — never the tick hot path; the Groww live WS capture and the Dhan §8 legs
are untouched. The §33 bulk-history/backtest-fetch ban otherwise stands: no multi-day
sweeps, no past-day backfills beyond the one-minute-lookback + 15:31 post-session sweep
patterns (the Dhan PR #1499 pattern, pending merge).

## §9.2 The KEEP endpoints — exact scope

| Endpoint | Scope (LOCKED) | Cadence | Destination table | Gate |
|---|---|---|---|---|
| `GET api.groww.in/v1/historical/candles` (spot) | 4 Groww spot indices ONLY (was 3; INDIA VIX added 2026-07-13 per `groww-second-feed-scope-2026-06-19.md` §38.7 — runtime-resolved from the day's Groww master, SPOT ONLY): `NSE-NIFTY` / `NSE-BANKNIFTY` / `BSE-SENSEX` + the resolved INDIA VIX groww_symbol, segment CASH; `candle_interval="1minute"`; day-granular window + client-side minute filter; `Authorization: Bearer <shared-minter SSM read-only token>` + `x-api-version: 1.0` | once per minute close, [09:15, 15:30) IST trading days, + one bounded 15:31 sweep (the Dhan PR #1499 pattern, pending merge) | `spot_1m_rest` ONLY, `feed='groww'` (never `ticks`/`candles_*`/`historical_candles`) | `[groww_spot_1m]` config, serde default OFF, base.toml opts in |
| `GET api.groww.in/v1/option-chain/exchange/{e}/underlying/{u}?expiry_date=...` | the SAME 3 underlyings, CURRENT (nearest ≥ today) expiry only, from the already-ingested Groww instruments CSV | ~~once per minute, SEQUENCED after the Groww spot fetch; own min-gap pacing~~ **SUPERSEDED 2026-07-14 by the §9.7 auto-ladder:** once per minute on the chain leg's OWN minute-boundary timer (close + 300 ms), the 3 underlyings CONCURRENT within the wave (min-gap deleted) | `option_chain_1m` ONLY, `feed='groww'` | `[groww_option_chain_1m]` config — **DEFAULT-OFF** pending first-live-session verification + a dated note; **flipped ON in base.toml 2026-07-13 after the live probe PASSED (§38.6 of the groww-scope file; the serde DEFAULT stays OFF)** |
| `GET api.groww.in/v1/historical/candles` (contracts) | a BOUNDED selected set of active option contracts (`segment=FNO`, `groww_symbol` like `NSE-NIFTY-04Jan24-19200-CE`; envelope cap per minute; selection fed by the chain snapshot / instruments master) | once per minute, after the chain leg | NEW `option_contract_1m_rest` ONLY (`feed` in DEDUP key; retention registered) | config-gated, serde default OFF |

## §9.3 Honest envelope (mandatory per operator-charter §F)

- **Just-closed-minute freshness is UNDOCUMENTED and UNVERIFIED-LIVE** — Groww documents no
  availability delay for the sealing minute; the first live session is the probe. The
  fetchers MEASURE close-to-data latency (per-row column + `tv_groww_spot1m_close_to_data_ms`
  / `tv_groww_chain1m_close_to_data_ms` histograms + a plain-English daily digest line) and
  NEVER assert "within a second" — the measured number is always shown (Quote 2).
- **Rate-bucket unknown:** the docs' type-level table (Live Data 10/sec + 300/min; no
  per-day cap) does not NAME the `/historical/*` or `/option-chain/*` buckets — conservatively
  ASSUMED Live Data. Our ~6–12 requests/min is far inside either reading; 429s are counted,
  never out-polled. Capacity verdict (2026-07-13 docs research): the buckets are TYPE-LEVEL
  POOLED (exhausting one API throttles the whole type; Orders changed 15→10 between Dec'25
  and Mar'26 — the numbers CAN change, re-verify on the box), and Groww documents NO
  Retry-After/ban/cooldown for 429 while the SDK ships ZERO client-side throttling — pacing
  (minute-boundary bursts spread to ≤6 req/s against the shared 10/s ceiling) and timeouts
  are entirely ours; worst-case ~18 req/min ≈ 6% of the 300/min budget solo, ~66% with
  in-session BruteX co-tenancy — still inside.
- **Shared-account budget note:** whether Groww scopes rate limits per API key, per token,
  or per account is officially UNSTATED (Unknown). Both BruteX and TickVault present the ONE
  shared daily minter token, so the bucket is EFFECTIVELY shared for us either way — an
  Assumed inference from the single shared token, not a documented fact. BruteX's bulk
  historical pulls are nightly / post-market — TIME-DISJOINT from our in-session per-minute
  pulls (Assumed; coordinate before relying on tighter headroom).
- V2 candle timestamp type (string vs epoch) is UNVERIFIED-LIVE — defensive dual-format
  parse; zero-trade option-strike minutes may be legitimately absent (counted, never
  fabricated).
- Cold-path only; zero hot-path involvement; zero new WebSocket; token READ-ONLY from SSM
  (never minted — `groww-shared-token-minter-2026-07-02.md`); §28 indicators/strategies
  boundary untouched.
- **Burst arithmetic (2026-07-14 auto-ladder — supersedes the "≤6 req/s" pacing line
  above for the Groww legs; full contract in §9.7; numbers RECOMPUTED the same day for
  the fix-round HIGH-1 rung jitter):** the shipped `two_wave` tier bursts ≤ 4 req/s at
  the boundary (3 chain at close+300 ms, 4 spot at close+1,350 ms — the 1,050 ms wave
  separation keeps every rolling second single-wave, and both legs compute the wake from
  the MILLISECOND clock so the separation holds exactly — fix-round CRITICAL-1; the
  original whole-second else-branch could collapse it to ~51 ms); the probe-gated
  `seven_concurrent` tier bursts 7 req/s. Each spot target's re-poll rung schedule is
  jittered by slot × 150 ms in ALL tiers (fix-round HIGH-1 — the Dhan-leg precedent), so
  the honest vendor-lag worst case (jittered rung stragglers inside one rolling second)
  is 6 req/s solo for the rungs, 8 with the contract leg's 2/s (pre-jitter: 8 and 10 —
  AT the ceiling), and 9 for the seven tier's initial-wave-plus-rungs (pre-jitter 11,
  above the ceiling) — all const-asserted; still zero margin over the assumed BruteX
  ~3/s co-tenancy, which is why any live 429 AUTO-DEMOTES the tier down the §9.7(3)
  ladder (one coded warn per level + `tv_groww_rest_burst_demoted_total{level}`), never
  out-polled. LOW-2 honest note (same fix round): the contract leg now starts ~2–6 s
  earlier than pre-Stage-1 (the chain leg completes faster), so its 2/s stream stacks
  INSIDE the spot rung windows — counted inside the solo const-assert, zero co-tenant
  margin beyond it, accepted by design. Per-minute totals stay ≤ 55 (30 contract + 20
  spot + 3 chain + 2 warm-up) ≈ 18% of the 300/min budget — const-asserted in
  `crates/common/src/constants.rs`.
- **Decision-freshness gate (2026-07-13, recorded with PR-4 — the operator's verbatim
  intent: "we cannot rely on backfill — within the particular second or few seconds it
  should definitely be pulled for TRADING DECISIONS; we need precise filling"):**
  backfill/sweep-repaired rows in `spot_1m_rest` / `option_chain_1m` /
  `option_contract_1m_rest` are RECORD-COMPLETENESS data (backtest parity, cross-verify,
  audit) — NEVER trading-decision inputs. Any future strategy consumer MUST fail closed on
  staleness (a row older than a configured freshness threshold ⇒ no trade that minute);
  stale rows are mechanically distinguishable today (`close_to_data_ms ≥ 60000` on
  backfilled rows vs ~1-2 s own-fire; the `rest_fetch_audit` outcome names the recovery
  path). No strategy code without its own dated operator scope (§28 boundary). Full rule:
  `groww-second-feed-scope-2026-06-19.md` §38.8.

## §9.4 What a PR that violates this grant looks like (REJECT)

- Any BULK Groww historical fetch (multi-day sweeps, past-day backfills beyond the
  one-minute-lookback / 15:31-sweep patterns) — §33 of the groww-scope file stands.
- Extends any leg to other symbols/segments/expiries/timeframes, or lifts the contract-set
  envelope cap, without a fresh dated operator quote HERE (and in §38) first.
- Writes any leg's output to `ticks`, `candles_*`, `historical_candles`, or any table other
  than `spot_1m_rest` / `option_chain_1m` / `option_contract_1m_rest` (live-feed purity).
- Converts the per-minute schedule to unbounded/tighter polling, or exceeds the shared Live
  Data 10/sec + 300/min budget share.
- Mints a Groww token, caches one past an auth failure, or reads credential params
  (token-minter lock 2026-07-02).
- Ships `[groww_option_chain_1m]` DEFAULT-ON before first-live-session verification AND a
  fresh dated quote recorded here.
- Involves the tick hot path, the WS read loops, or any strategy/indicator/risk path.
- Re-adds any OTHER §3 REMOVE-row endpoint (Dhan or Groww) under cover of this grant.

Any such PR MUST be rejected in review even if the operator approves verbally — the operator
must update this §9 FIRST with a dated quote.

## §9.5 Auto-driver / Insta-reel explanation

> Sir, remember the two new drawers we opened for supplier Dhan's official minute-price cards?
> The operator now says: do the EXACT same thing with supplier Groww's phone. Once every
> minute the boy makes one quick call to Groww for the official last-minute price card of the
> same 3 big baskets, files it in the SAME drawers (with a "from Groww" stamp so the two
> suppliers' cards never mix up), then a second call for Groww's option-coupon sheet, and a
> third short call for the price cards of just the FEW coupons we actually care about — those
> go in one small new drawer. And on every card the boy writes HOW MANY SECONDS after the
> minute ended the card arrived — we never brag "within a second", we show the stopwatch. What
> he must NEVER do: phone Groww asking for last month's whole record book — that call is still
> banned.

## §9.6 Trigger (auto-loaded)

Covered by the §6 trigger list (extended 2026-07-13 with the `groww_spot_1m` /
`groww_option_chain_1m` / `option_contract_1m_rest` / `v1/historical/candles` /
`v1/option-chain` strings and the §9 module paths).

## §9.7 — 2026-07-14: rate-safe AUTO-LADDER replaces the sequenced-after-spot cadence (dated amendment)

**Operator authorization (2026-07-14, relayed verbatim via the coordinator
session):** *"approved and go ahead with the recommendation"* — the
recommendation being the rate-safe auto-ladder rebuild of the per-minute Groww
REST legs so worst-case DECISION data lands < 5 s after minute close, with the
operator's stated preference for the 7-concurrent burst held PROBE-GATED
behind the off-hours rate probe (the shipped default is the safer two-wave
shape).

**What changes (the §9.1/§9.2 "sequenced after the Groww spot fetch" +
"own min-gap pacing" cadence contract is SUPERSEDED for the Groww legs):**

1. **Self-imposed pacing DELETED.** The chain leg no longer waits for the
   spot leg's minute-done signal nor the 2.5 s fallback timer — it fires on
   its OWN minute-boundary timer; the 1,000 ms inter-underlying chain min-gap
   is deleted; the spot targets fetch CONCURRENTLY instead of sequentially.
   (~4.5 s of self-imposed latency removed; measured chain round-trip is
   ~0.2 s per the 2026-07-13 live probe.)
2. **Two burst tiers (`[groww_rest_burst] tier`):**
   - `two_wave` (the SHIPPED default; serde default too): 3 chain requests
     concurrently at close + 300 ms; 4 spot requests concurrently at
     close + 1,350 ms. The 1,050 ms wave separation keeps every rolling
     1-second window single-wave ⇒ boundary burst ≤ 4 req/s.
   - `seven_concurrent` (the operator preference — PROBE-GATED, never the
     default): all 7 requests concurrently at close + 300 ms (7/10 of the
     documented ceiling solo; zero margin at the assumed BruteX ~3/s
     co-tenancy anchor). Promotion = a config flip + a fresh dated note HERE
     after the §9.7(5) probe passes.
3. **AUTO-DEMOTE (a LADDER since the same-day fix round — review
   MEDIUM-1):** any HTTP 429 on any Groww REST leg (spot / chain /
   contract) steps the session ONE shape down
   `seven_concurrent → two_wave → two_wave + 350 ms intra-wave stagger →
   fully-sequential-within-wave` (the sequential floor spaces wave slots
   a whole per-slot hard budget apart — the pre-Stage-1 one-at-a-time
   pacing shape; a 429 at the floor is a no-op). One coded warn per
   demotion LEVEL (SPOT1M-01 / CHAIN-02 `stage="burst_demoted"` — no new
   ErrorCode variants) + `tv_groww_rest_burst_demoted_total{level}`; boot
   resets to the configured tier.
4. **WARM-UP (`[groww_rest_burst] warm_up`, base.toml ON):** at minute
   boundary − 4 s each leg sends ONE lightweight UNAUTHENTICATED GET on its
   own client (response discarded; the 401/400 still re-establishes an
   idle-closed TLS/H2 connection before the critical window), bounded by its
   own 3 s timeout so a fire can never start late. ≤ 2 requests in a second
   that never overlaps the waves — counted in the budget arithmetic.
5. **OFF-HOURS RATE PROBE (env-gated `TICKVAULT_GROWW_RATE_PROBE=1`, default
   OFF — OPERATOR-TRIGGERED, never scheduled):** escalating bursts
   4 → 6 → 8 → 11 req/s (one second each, ~10 s pause between steps, max 2
   rounds, ~58 requests total) against the granted candles endpoint;
   REFUSED inside the [08:30, 16:00) IST wall-clock blackout window on ANY
   day — trading day or not (same-day fix round, SECURITY-MEDIUM: the
   original `trading_day && [09:00, 15:35)` gate depended solely on the
   trading calendar, so a stale holiday list could fire the burst
   mid-session; the unconditional wall-clock window has no calendar lookup
   to fail-open on). CO-TENANCY (review MEDIUM-2): BruteX's bulk pulls are
   nightly/post-market (§9.3) and the blackout cannot see BruteX's
   schedule — the operator MUST coordinate the probe run with BruteX's
   nightly window before arming the env var. Per-step 429 count + latency
   as structured log lines + counters; writes NO data tables. Its verdict
   is the ONLY gate that can promote `seven_concurrent`. (The probe's
   11 req/s top step over-tests: with the fix-round rung jitter the
   seven-tier lag-worst shape is 9 req/s — the 11 step is kept as
   deliberate margin.)
6. **What does NOT change:** the KEEP endpoints, destination tables, DEDUP
   keys, token discipline (SSM read-only, never minted), the bounded spot
   re-poll ladder + backfill + 15:31 sweep (never-skip capture is a hard
   constraint — rungs landing after the decision window are record-only),
   the per-leg escalation edges, the Dhan legs (completely untouched), the
   chain→contract sequencing, and the §38.8 decision-freshness gate.
   Timeouts TIGHTEN: chain 10 s → 4.5 s, spot 5 s → 3.5 s (per-leg budgets
   re-derived and const-asserted).

---

# §10. Groww ORDER-SIDE REST/WS — gated KEEP class (operator authorization 2026-07-14)

## §10.0 The verbatim operator authorization (2026-07-14 — preserve exactly)

**Operative authorization — the operator's DIRECT dated in-thread confirmation (2026-07-14, typed by Parthiban into this session's thread, event `321350d4-cf70-4a1c-88fc-36584527c8fd`), verbatim:**

> "confirm — apply the Groww order scope-unlock PR-0. Build only, behind the OFF switch, no live orders"

**Originating build directive (same day, relayed verbatim via the coordinator session):**

> "build design architect and even integrate everything entirely… only when I turn on/off or enable live orders then live orders should be placed."

## §10.1 The grant — one paragraph

The market-data-only ban of §1/§2 is NARROWLY extended to authorize the Groww
ORDER-SIDE surface — but ONLY behind the 4-gate live-fire lattice of
`groww-second-feed-scope-2026-06-19.md` §39. NO Groww quote/LTP REST pull is
authorized (that stays BANNED — §3 REMOVE class); NO bulk historical/backtest
fetch is authorized (§33 stands). Order MUTATIONS (create/modify/cancel, smart
orders) are HARD-LOCKED until the operator's explicit future dated live-orders
enable (§39.2 Gates 1–4 all aligned). Order-side READ-ONLY GETs (order/trade
list+detail+status, positions, holdings, margins, user profile) are per-area
config-gated DEFAULT-OFF + market-hours-only — the cold-path scheduled-read
discipline, no order placed. The order-update / position-update WS subscriptions
ride the EXISTING single Groww feed connection (no new connection). All calls
carry the shared-minter SSM READ-ONLY token (never mint — token-minter lock
2026-07-02). Cold-path only; the tick hot path + the live feed + the §8/§9 REST
legs are untouched.

## §10.2 KEEP-GATED endpoint table (all gated per §39.2 — nothing runs by default)

| Endpoint / function | Transport | Class | Verdict |
|---|---|---|---|
| `POST /v1/order/create` · `/modify` · `/cancel` | REST | order MUTATION | **KEEP-GATED** — operator-live-orders-enable-ONLY (Gates 1–4; `GROWW_ORDER_LIVE_FIRE` false) |
| `/v1/order-advance/create` · `/modify/{id}` · `/cancel/{...}` (smart orders) | REST | order MUTATION | **KEEP-GATED** — operator-live-orders-enable-ONLY |
| `GET /v1/order/list` · `/detail/{id}` · `/status/{id}` · `/status/reference/{ref}` · `/trades/{id}` | REST | order-side READ | **KEEP-GATED** — `[groww_orders] orders_read`, default-OFF + market-hours-only |
| `GET /v1/positions/user` · `/positions/trading-symbol` | REST | portfolio READ | **KEEP-GATED** — `[groww_orders] portfolio_read`, default-OFF + market-hours-only |
| `GET /v1/holdings/user` | REST | portfolio READ | **KEEP-GATED** — `[groww_orders] portfolio_read`, default-OFF + market-hours-only |
| `GET /v1/margins/detail/user` · `POST /v1/margins/detail/orders` (margin calculator) | REST | margin READ | **KEEP-GATED** — `[groww_orders] margin_read`, default-OFF + market-hours-only |
| `GET /v1/user/detail` | REST | user READ | **KEEP-GATED** — `[groww_orders] user_read`, default-OFF + market-hours-only |
| order-update WS (`subscribe_equity_order_updates` / `subscribe_fno_order_updates`) + `subscribe_fno_position_updates` (on the EXISTING feed connection) | WS | order/position update stream | **KEEP-GATED** — gated with the order-side (no new connection) |

## §10.3 What a violating PR looks like (REJECT)

- ANY Groww order-side call site OUTSIDE `crates/trading/src/oms/groww/` or not
  behind the 4-gate lattice (§39.2 / Gate 5).
- ANY Groww quote/LTP REST pull — stays BANNED (§3 REMOVE class; §1/§2).
- ANY bulk Groww historical/backtest fetch — stays BANNED (§33).
- A Groww MUTATING order request while any of Gates 1–3 is unaligned.
- Minting a Groww token, caching one past an auth failure, or reading the
  credential params (token-minter lock 2026-07-02).
- Flipping a read-only gate ON without market-hours gating, or DEFAULT-ON, or a
  live-fire gate without a fresh dated quote editing §39 + §10 first.

Any such PR MUST be rejected in review even if the operator approves verbally —
the operator must update THIS §10 first with a fresh dated quote.

## §10.4 Honest envelope (mandatory per operator-charter §F)

> "The order-side ships DARK behind §39's four build-failure-ratcheted gates —
> a default build has no Groww order code and no request fires until a dated
> operator enable. Read-only GETs are market-hours-gated and place no order.
> NOT claimed: live Groww order behaviour (PAPER-MODE tested vs
> `docs/groww-ref/16` only, UNVERIFIED-LIVE) or that our key carries order
> ENTITLEMENT (UNPROBED). Quote/LTP REST + bulk history stay banned."

## §10.5 Auto-driver / Insta-reel explanation

> Sir, the "no price-phone-calls" rule still holds — no ringing Groww to ask a
> price. NEW: we may build an ORDERING desk with a four-lock safe on the "place
> order" button. Reading the order book / holdings / margin is allowed but ONLY
> during shop hours and ONLY when that little switch is on. The real "place a
> live order" button stays behind all four locks until you, on a dated day, open
> them yourself.

## §10.6 Trigger (auto-loaded)

Covered by the §6 trigger list (extended 2026-07-14 with `v1/order/`,
`order-advance`, `margins/detail`, `holdings/user`, `positions/user`,
`v1/user/detail`, `groww_orders`, `GROWW_ORDER_LIVE_FIRE`, `oms/groww`, and the
`broker_order_events` seam).

---

# §11 — 2026-07-14 operator re-assertion: Dhan spot-1m + option-chain REST are ENABLED classes

## §11.0 The verbatim operator quotes (preserve exactly, do not paraphrase — expletives included)

**Quote 1 (2026-07-14, verbatim):**
> "dhan option chain should be enabled why the fuck this is disabled ... only live feed is disabled"

**Quote 2 (2026-07-14, verbatim):**
> "market feed ... it should be clearly historical data api for spot 1m"

## §11.1 The re-assertion — one paragraph

`POST /v2/charts/intraday` (interval `"1"` — the spot-1m leg) and
`POST /v2/optionchain` (+ `POST /v2/optionchain/expirylist`) are **KEEP /
RE-AUTHORIZED** classes. This section RE-ASSERTS the existing §8 grant
(2026-07-12; the chain half flipped ON 2026-07-13 after the live entitlement
probe PASSED — §8.7) with tonight's quotes, so the §3 REMOVE-row HISTORY
(the pre-§8 removals of `charts/intraday` / `optionchain`) can never again be
misread as "these endpoints are disabled". The §3 rows already carry the
re-authorization annotations; this section is the dated, quote-backed record
that they are ENABLED classes, permanently.

## §11.2 The factual config truth (Verified, 2026-07-14)

- **Both legs are `enabled = true` in `config/base.toml` and running in
  prod** — `[spot_1m_rest]` (the §8 spot half) and `[option_chain_1m]`
  (flipped ON 2026-07-13 per §8.7; the serde DEFAULT stays OFF, fail-safe).
- **The ONLY disabled Dhan surface is the live WebSocket feed** — the
  2026-07-13 retirement (`websocket-connection-scope-lock.md` "2026-07-13
  Amendment"; operator Quote 1 above: "only live feed is disabled").
- **The apparent "disabled" symptom is NOT a config state:** it is the
  `charts/intraday` VENDOR-SIDE zero-candle serving issue — the SPOT1M-01
  `empty` class, running ~14 days (2xx responses carrying no same-day
  candles), diagnosed by the #1543/#1524 raw-body serving-delay probes at
  the next 09:16 IST fire (`rest-1m-pipeline-error-codes.md` §1, the
  2026-07-14 empty-class split + one-shot probes). A vendor not serving
  data is a measured degrade, never a reason to call the leg "disabled".

**2026-07-17 truth-sync:** the statement above ('Both legs are enabled = true
in config/base.toml and running in prod') describes the pre-cadence state. As
of 2026-07-17 the four legacy per-minute leg sections are `enabled = false` in
base.toml and the SAME pulls fire from the cadence scheduler lane
(`[cadence] enabled = true`, real broker executors — see
`cadence-error-codes.md` §0c). Endpoints, SIDs, tables, DEDUP keys and budgets
are unchanged; only the fire-timing owner moved. The §8/§9 grants continue to
govern the cadence executors' calls.

## §11.3 What stays REMOVED (explicit, per Quote 2)

**`POST /v2/marketfeed/quote` and `POST /v2/marketfeed/ltp` REMAIN REMOVED**
(the §3 REMOVE row stands). Per Quote 2, the spot-1m data source is
"clearly historical data api" — any cadence-scheduler spot slot MUST use
`charts/intraday` under the Data-API 5/sec bucket, NEVER the marketfeed
quote endpoints (Quote-API 1/sec bucket). Re-adding a marketfeed caller
requires a fresh dated quote HERE first.

## §11.4 Cross-references + honest envelope

Consistent with `dhan-rest-only-noise-lock-2026-07-14.md` §1 (same-day
operator lock: "for Dhan except spot 1m and option chain nothing else should
work") and with this PR's cross-source-chain-coverage rule. Honest envelope:
this section changes ZERO code and ZERO config — it is the dated record that
the two legs are authorized + enabled; whether Dhan actually SERVES same-day
intraday candles remains the open vendor-side question the §11.2 probes
measure (the chain leg is serving normally — 735/735 on 2026-07-14).

## §11.5 Trigger (auto-loaded)

Covered by the §6 trigger list (the `charts/intraday`, `optionchain`,
`spot_1m_rest`, `option_chain_1m` strings already activate this file).
(2026-07-16, operator directive events 38df2073 + 157f7cd0) SUPERSEDED wording: "on the existing feed connection (no new connection)" predates the 2026-07-15 Groww live-feed retirement. There is no live Groww feed connection anymore, so the authorized order/position/trade PUSH channel opens ONE NEW dedicated NATS-over-WS connection (`wss://socket-api.groww.in`, order/position/trade events only). Config `order_push_enabled`, module `oms/groww/push/`, codes GROWW-PUSH-01..04.

(2026-07-16) RE-KEPT as live-feed-AUTH class for the order-push channel — `POST api.groww.in/v1/api/apex/v1/socket/token/create/` mints the per-session NATS user JWT the order channel needs (operator: "use the socket-token the Groww channel needs"). The ACCESS-token minter lock (groww-shared-token-minter-2026-07-02.md) is UNTOUCHED: the access token stays SSM read-only, never minted by TickVault.

### §10 addendum — 2026-07-21: order-push PAPER ACTIVATION prep (DRAFT PR; operator-go pending)

Prep lane (coordinator-routed, 2026-07-21): the two order-push gates flip to `true` in
`config/base.toml` (`[groww_orders] order_push_enabled` + `[dhan_order_push] enabled`),
activating the §10 KEEP-GATED order/position/trade PUSH channels in receive-only PAPER
mode (operator 2026-07-16, events 38df2073 + 157f7cd0). The Groww per-session
socket-token mint stays the sanctioned live-feed-AUTH class; the ACCESS-token minter
lock is untouched (SSM read-only, never minted). Order MUTATIONS stay hard-locked
(Gates 1–4; `GROWW_ORDER_LIVE_FIRE` false); the read-only GET areas stay OFF — this PR
flips nothing else. The operator's go for the merge lands here verbatim:
<OPERATOR-GO-HERE>

---

# §12 — SOCKETS-ONLY: every remaining market-data REST pull is REMOVED (operator directive 2026-09-16)

> **Authority:** this section SUPERSEDES §8 (the Dhan per-minute spot-1m +
> option-chain scheduled-pull KEEP class), §11 (the 2026-07-14 re-assertion that
> those two legs are ENABLED classes), and the market-data half of §3's KEEP
> rows. It also reverses the `websocket-connection-scope-lock.md` 2026-08-11
> SECOND-quote REJECT row *"Stands down, disables, or starves ANY per-minute
> REST leg for Dhan or Groww in the name of the live lane"* — that row was
> written when the Dhan live WebSocket had been retired and REST was the only
> market data there was. It is not that any more.
>
> **Recorded BEFORE any code change, per the rule-file-first law.**

## §12.0 The verbatim operator demand (preserve EXACTLY, typos included)

> "Dude except sockets remove all the entire remaining rest api call related implementations ddue okay?"

## §12.1 What "except sockets" means, decided against this file's OWN §2

§2 of this file already answers the boundary question, and it was written for
exactly this trap. It records that a LITERAL "kill ALL REST" is
**self-contradictory**, in its own words: it *"would also kill the live-feed
AUTH and the static instrument-master CSVs — and **without those the live feed
cannot connect or map a single tick**, so the literal lock destroys the very
feed it wants to keep."*

That is not an interpretation invented to soften the directive. It is the
standing definition in the file the directive edits, and it is **VERIFIED in
source today, twice**:

| Verified | Evidence |
|---|---|
| A socket CANNOT dial without AUTH REST | `websocket/connection.rs:1326` calls `build_feed_url(endpoint, base_url, &token, &client_id)`; the URL is `wss://api-feed.dhan.co/?version=2&token=<JWT>&clientId=<ID>&authType=2`. `dhan_feed_stack.rs::current_feed_token` reads the `TokenManager` handle, whose only two writers are `POST auth.dhan.co/app/generateAccessToken` and `GET /v2/RenewToken`. Its own docblock: *"there is no second credential path."* |
| A socket CANNOT name a contract | `ParsedTick` (`tick_types.rs:15-29`) carries `security_id` + `exchange_segment_code` + prices. **No symbol, strike, expiry, leg or lot size.** A socket can only echo ids you already subscribed. Contract identity must come from outside the socket. |

So the sockets keep exactly the two classes §2 already names as their structural
prerequisites, and **everything else that fetches market data over HTTP is
removed.**

## §12.2 The disposition table (every row Verified in source 2026-09-16)

| Class | Endpoints | Verdict | Why |
|---|---|---|---|
| **AUTH** | `POST auth.dhan.co/app/generateAccessToken`, `GET /v2/RenewToken`, the `dhan-token-minter` Lambda | **KEEP** | produces the JWT the socket URL embeds — §2 class 1; removing it dials nothing |
| **INSTRUMENT IDENTITY** | `GET images.dhan.co/api-data/api-scrip-master-detailed.csv`, `GET niftyindices.com/IndexConstituent/<slug>.csv` | **KEEP** | produces the `security_id` map the sockets subscribe with — §2 class 2; static daily reference files, not prices. §1 of this file bans *"REST prices, OHLCV, quotes, option-chain"* and these are none of those |
| **MARKET DATA** | `POST /v2/charts/intraday` (spot-1m), `POST /v2/optionchain`, `POST /v2/optionchain/expirylist` | **REMOVE** | this is the class the directive names. The 16 sockets carry the same instruments live |
| **VERIFICATION** | `POST /v2/charts/intraday` in `dhan_live_crossverify.rs` (15:41 compare) | **REMOVE — see §12.4, this is the one that costs something** | |
| **DEAD** | `ip_verifier.rs` (5 fns), `ip_monitor.rs` (2 fns), `DHAN_CHARTS_HISTORICAL_PATH`, `DHAN_NSE_HOLIDAY_CROSS_CHECK_URL` | **REMOVE** | **zero production call sites**, Verified by workspace scan. Free |
| **NOT broker REST** | QuestDB `/exec` + ILP (our own database over HTTP), Telegram `sendMessage`, AWS SDK (SSM/S3/SNS/CloudWatch/EC2) | **KEEP** | none of these is a market-data REST call to a broker |
| **ORDER SIDE** | 51 `api.dhan.co/v2/*` URLs in `oms/api_client.rs`, `/v2/positions`, margin gate | **UNTOUCHED by this directive** | the directive says *market-data*-adjacent "rest api call related implementations"; the order surface is separately locked (`dry_run: true` hardcoded, §39 four-gate lattice) and removing it needs its own dated quote |

## §12.3 The depth question, and the stale prose that would have answered it wrongly

The obvious objection is that `websocket-connection-scope-lock.md:625` (the
2026-08-11 SECOND quote) calls the option-chain REST pull *"the sanctioned depth
instrument source"*, so deleting it should blind the 10 depth sockets.

**That prose is STALE, and the code has not depended on it since the same day.**
The THIRD quote of 2026-08-11, 50 lines below in the same file, REVERSED the
instrument-master ban that forced the chain to be the source (*"Q3 IS REVERSED:
the daily Dhan master CSV … is ORDERED BACK"*). The code followed the reversal;
the prose at `:625` was never annotated.

Verified in source 2026-09-16:

- `dhan_depth_universe.rs:1097` — `load_depth_candidates`, the per-minute
  steering path, opens with `read_contract_artifact(date_ist)`. On failure it
  returns `Vec::new()` — **it does not query the chain.**
- `dhan_feed_stack.rs:10151` — boot attach calls `load_depth_universe_from_master`
  FIRST; the `option_chain_1m` SQL is only the `None` fallback at `:10161`.
- `depth_seed.rs:28` validates every seeded id against **today's contract
  artifact**, never the chain.
- The master is strictly RICHER: `ContractRow` carries security_id, segment,
  class, expiry, strike (paise), CE/PE, underlying and **lot_size** for
  **121,674** contracts, against the chain's ~1,250 INDEX-option legs
  (`contract_underlying_map.rs:20`, measured) — which cannot represent a stock
  option at all.

So depth loses its boot FALLBACK, not its source. **A doc line at `:625` is
being annotated in lockstep with this section**, because a future session
trusting it would conclude that deleting the chain kills depth — the
false-finding class this repository records for `day_ohlc_tracker` (2026-08-12).

## §12.4 What is LOST — stated plainly, not buried (Rule 11)

1. **The 15:41 cross-verification dies, and it is the ONLY ground truth the
   revived Dhan feed has.** It compares our captured candles against Dhan's own
   official minute tape. Every other signal in the lane reports whether the
   machinery RAN; this is the only one that reports whether the numbers are
   RIGHT. After this, "the feed works" rests on internal consistency alone.
   Removing it also retires the two alarms
   `errcode-ws-gap-03-xverify-{vacuous,failed}` (§2.3f of the noise lock) and
   the `-diverged` alarm (§2.3k), since a filter whose emit site is gone is a
   permanently-green dead monitor.
2. **`spot_1m_rest` and `option_chain_1m` stop receiving rows.** The TABLES are
   retained (data already captured stays; they are not SEBI tables but deleting
   history buys nothing). Any consumer reading them for a *current* value gets
   the last row before this change — so every read site must be removed with the
   writer, not left pointing at a frozen table.
3. **The spot-price QuestDB backstop keeps working and is NOT this class.**
   `dhan_contract_universe.rs:1531` queries `FROM ticks` — our own database,
   our own socket-captured rows. It is not a broker REST pull.

## §12.5 ⚠ A FALSE-OK this directive exposes, and it is worth more than the removal

`config/base.toml` reads `[spot_1m_rest] enabled = false` (:697) and
`[option_chain_1m] enabled = false` (:750). **Both legs fire anyway.**
`[cadence] enabled = true` (:1029), and `dhan_cadence_executor.rs:341-343`
builds `intraday_url` / `chain_url` / `expirylist_url` and calls the same
`*_fetch_once_unpaced` functions. The legacy legs were stood down 2026-07-17
under RS3 mutual exclusion and **the HTTP moved, it did not stop.**

So anyone reading base.toml today concludes these two REST pulls are off. They
are not. That is the false-OK class rule 11 forbids, and it means the removal
must land in the **cadence executor**, not in a config flag — flipping
`[cadence] enabled` would stand down every other cadence lane with it.

## §12.6 What a PR that violates §12 looks like (REJECT)

- Removes the AUTH REST calls or the token minter — every socket goes dark
  (Verified at `connection.rs:1326`).
- Removes the daily master CSV or the niftyindices constituent fetch — the live
  universe collapses to the 4 hardcoded `SPOT_1M_REST_INDICES` and BOTH depth
  pools open zero sockets. That is the 99.98% collapse
  `tv-<env>-errcode-ws-gap-03-universe-collapse` exists to page on.
- Removes a leg's HTTP while leaving its ALARM, its EMF metric name, or its
  metric filter in place — a filter whose emit site is gone reads permanently
  green (the `ws-reinject-01` / `tick-conserve-01` precedent, retired twice).
- Removes a WRITER and leaves a READER pointed at the now-frozen table.
- Stands the legs down by flipping `[cadence] enabled = false` — that kills
  every other cadence lane as collateral (§12.5).
- Deletes `spot_1m_rest` / `option_chain_1m` / `rest_fetch_audit` TABLE ROWS —
  the writer is authorized for removal, the history is not.
- Touches the order-side REST surface, `dry_run`, or the §28 frozen
  indicator/strategy area under cover of this directive.
- Claims the feed is verified after the cross-verification is gone.

## §12.7 Trigger

Covered by the §6 trigger list. Reinforced on any session editing
`dhan_cadence_executor.rs`, `spot_1m_rest_boot.rs`, `option_chain_1m_boot.rs`,
`dhan_live_crossverify.rs`, `ip_verifier.rs`, `ip_monitor.rs`, or any file
containing `charts/intraday`, `optionchain`, `expirylist`, or `SOCKETS_ONLY`.

---

## ⚠ §12.8 — CORRECTED 2026-09-16 (same day, hours later): §12 names FOUR things wrongly, and two of them would break production

**No new authorization is claimed.** §12 above is the operator's directive and
its disposition stands unchanged. What follows are FACTUAL corrections to the
manifest §12 gives, found by three parallel mapping agents commissioned to
produce the deletion manifest BEFORE any code moved. Each is verified in source
at the cited file:line. §12 is left standing per house convention; where it and
§12.8 conflict, §12.8 wins.

### (a) The table names in §12 are the LEGACY names. The wire names are different.

| §12 / module name | REAL QuestDB table | Constant |
|---|---|---|
| `spot_1m_rest` | **`rest_spot_1m`** | `spot_1m_rest_persistence.rs:40` |
| `option_chain_1m` | **`rest_option_chain_1m`** | `option_chain_1m_persistence.rs:61` |
| `option_contract_1m_rest` | **`rest_option_contract_1m`** | `option_contract_1m_rest_persistence.rs:60` |
| `rest_fetch_audit` | `rest_fetch_audit` (unchanged) | `rest_fetch_audit_persistence.rs:51` |

Both persistence modules carry BOTH constants — e.g.
`LEGACY_SPOT_1M_REST_TABLE = "spot_1m_rest"` at `:44` — so the names §12 uses
exist in source and grep cleanly. **That is exactly what makes this dangerous.**

§12.6's REJECT row reads *"Removes a WRITER and leaves a READER pointed at the
now-frozen table."* A removal PR that greps the §12 names finds **zero readers**,
passes its own review against this file, and leaves every reader in place. The
checkable rule was written against names the readers do not use.

**This is the same class as the 2026-09-12 `top_volume` rename** recorded in
`CLAUDE.md`'s storage map: a stale name inside a *runnable* check costs more than
a stale name in prose, because the check reports success. Here the check is a
REJECT row rather than a SQL statement, and it fails the same way.

### (b) ⚠ THE TRAP §12 DOES NOT NAME — a permanently-RED alarm

`tv_rest_1m_fire_heartbeat` has exactly three producers, and **all three are
inside the removal set**: `dhan_cadence_executor.rs:605`,
`spot_1m_rest_boot.rs:2370`, `spot_1m_rest_boot.rs:3146`.

It is the SOLE metric behind `tv-<env>-market-hours-liveness-missing`
(`market-hours-liveness-alarm.tf:186`), and that alarm is
**`treat_missing_data = "breaching"`** (`:193`) — the file's own header at `:75`
states it verbatim: *"MISSING data PAGES during the gated window."*

**Deleting the producers without retiring or re-pointing that alarm pages the
operator every gated market window, every trading day, forever.** That is worse
than the dead-monitor class this file records repeatedly: a permanently-GREEN
monitor is ignored, but a permanently-RED one gets MUTED — and muting it
silently disables the app-liveness signal, which is a real one.

The alarm's own header already records one `metric_name` swap performed for this
reason (`:170-171`). The socket-era candidate is `tv_dhan_feed_last_tick_age_secs`,
already EMF-selected. **Re-pointing it is a DECISION, not a deletion**, and it is
NOT authorized by §12 — it needs its own dated line here.

**BINDING, added to the §12.6 REJECT list:** a PR that deletes any producer of
`tv_rest_1m_fire_heartbeat` without retiring or re-pointing that alarm — and
removing its gate membership from the `ALARM_NAMES` join in `market-hours-liveness-alarm.tf`
— in the SAME change is a REJECT.

### (c) `SPOT_1M_REST_INDICES` is NOT a REST constant. It is the live-universe fallback.

`constants.rs:1807`. Its name says REST; its load-bearing consumer is
`dhan_live_universe.rs:212`, where the four ids are the fallback the live
universe collapses to when the master artifact is unreadable.

**Deleting it dials zero sockets** — the 99.98% collapse that
`tv-<env>-errcode-ws-gap-03-universe-collapse` exists to page on. §12.6 already
bans removing the master CSV for that reason; this constant is the same hazard
wearing a REST name. **KEEP.**

### (d) The scope is larger than §12 implies: the cadence scheduler becomes DEAD

`CadenceExecutor` (`crates/core/src/cadence/executor.rs`) declares exactly three
methods — `fetch_chain`, `fetch_spot`, `fetch_expiry_list` — and **all three ARE
the removed legs**. The Groww executor was deleted 2026-08-21. So after this
removal `spawn_cadence_scheduler` (`cadence_boot.rs:72`) has no executor to
build, and `crates/core/src/cadence/{runner,schedule,gate,ladder,decision,assembly,expiry}.rs`
plus `main.rs:2410` are unreachable.

That is a further ~15,600 lines of `src/` across ~46 files, not the narrow leg
removal §12.2's table suggests. Recorded so the PR is scoped honestly rather
than discovered mid-review.

### (e) §12.4's loss list omits a third table, and understates the finality

§12.4 names the 15:41 cross-verification. Its module also owns
**`dhan_rest_1m_tape`** (`dhan_live_crossverify_persistence.rs:76`) — the raw
vendor tape — alongside the two audit tables. All three are in the Lambda's SEBI
keep-list (`operator_control_action_commands.rs:88,163`), so the wipe command
protects them; deleting the writer leaves them frozen, and DROPPING them is a
separate decision this file does not authorize.

**And the finality is worse than §12.4 states.** An exhaustive search for any
other comparator found none: `tf_consistency_boot` recomputes our own timeframes
from our own candles; `rest_candle_fold` is a writer and is disabled;
`volume_semantics_probe` is QuestDB-only and has zero callers; and
`brutex_crossverify` / `spot_crossverify` / `cross_verify_1m` /
`groww_cross_verify_1m` were all deleted in 2026-07-15 and 2026-08-21.

**After this removal there is ZERO mechanism anywhere in this workspace that
compares captured market data against any external record.** The India feed
carries no sequence number and no snapshot-on-subscribe, so nothing else can
answer *"are the numbers right"* — only *"did the machinery run"*.
`websocket-connection-scope-lock.md` states that a non-zero `compared` is *"the
ONLY evidence this repository can offer that the feed works"*. That evidence
source ends here.

### (f) Retention: the retained tables are NOT exempt

`RETENTION_EXEMPT_TABLES` lists the LEGACY names — DELIBERATELY, and its own doc
comment says why (the rename consumed them, and the coverage guard demands a decision about the surviving constant). That is NOT a defect and must not be "fixed". What it means is narrower: the LIVE names are in `DAY_PARTITIONED_TABLES` and ARE swept:

| Table | Class | Window |
|---|---|---|
| `rest_spot_1m` | Standard | 90 days |
| `rest_fetch_audit` | Standard | 90 days |
| `rest_option_chain_1m` | **MarketData** | **15 days** |
| `rest_option_contract_1m` | **MarketData** | **15 days** |

So §12's "the TABLES are retained" is true of the rows and NOT of their local
availability: retained chain history leaves EBS after 15 days. It is archived to
S3 fail-closed, never destroyed — but it stops being locally queryable.
Whether to move the three live names into the exempt list is an **operator
decision**, not a consequence of §12.

### (g) The DDL callers all live inside the deleted modules

`ensure_spot_1m_rest_table`, `ensure_option_chain_1m_table` and
`ensure_rest_fetch_audit_table` are called only from `cadence_boot.rs:158,171,177`
and the two boot modules. If the tables are retained, **a DDL caller must be
re-homed into a surviving boot step** — otherwise a future wipe leaves the
retained readers erroring on "table does not exist" instead of returning empty.

### What §12.8 does NOT change

The operator's directive; the KEEP classes (auth REST, instrument identity REST);
the REMOVE classes; the order-side carve-out; the SEBI never-delete rule; and
§12.4's honest loss, which is confirmed and widened rather than softened.

### The reusable half

Three of these seven — the table names, the heartbeat alarm, and
`SPOT_1M_REST_INDICES` — share one shape: **a name that describes what something
was called, not what it does now.** §12 was written from the module names and the
config section headers, both of which are accurate about the code's HISTORY and
wrong about its wiring. The rule-file-first law got the ordering right; what it
cannot do on its own is verify that the names in the rule are the names in the
running system. Mapping the manifest BEFORE the code is what caught it, and that
step is now part of the removal, not optional preparation for it.

---

## ⚠ §12.9 — CORRECTED 2026-09-16 (same day, hours later): §12.8 has two FALSE claims and one WRONG decision, and the removal has a CRITICAL blocker §12 never named

**No new authorization is claimed.** §12.0 is the operator's directive and its
disposition stands. What follows corrects §12.8 — which was itself written to
correct §12 — and records the one finding that changes the removal from a
deletion into a redesign. Every item below is verified in source at the cited
symbol. §12.8 is left standing per house convention; where it and §12.9
conflict, §12.9 wins.

### (a) ⚠ §12.8(a) states the reader-discovery hazard BACKWARDS

§12.8(a) says a removal PR that greps the **legacy** table names *"finds zero
readers, passes its own review against this file, and leaves every reader in
place."*

**That is the inverse of the truth, and following it would do the damage it
warns about.** The MODULE name and the CONSTANT name both carry the legacy
string, so every live reader's import line contains it:

```
crates/app/src/rest_candle_fold.rs       use ...::spot_1m_rest_persistence::SPOT_1M_REST_TABLE;
crates/app/src/tf_consistency_boot.rs    use ...::spot_1m_rest_persistence::SPOT_1M_REST_TABLE;
crates/app/src/feed_scoreboard_boot.rs   use ...::spot_1m_rest_persistence::SPOT_1M_REST_TABLE;
crates/app/src/market_ram_store_boot.rs  use ...::option_chain_1m_persistence::OPTION_CHAIN_1M_TABLE;
crates/app/src/dhan_depth_universe.rs    use ...::option_chain_1m_persistence::OPTION_CHAIN_1M_TABLE;
crates/storage/src/partition_archive.rs      crate::option_chain_1m_persistence::OPTION_CHAIN_1M_TABLE,
```

MEASURED: **29 files** outside the three persistence modules carry the legacy
string. Readers build their SQL through the CONSTANT
(`FROM {SPOT_1M_REST_TABLE}`), never through the wire literal — so grepping the
**NEW** names (`rest_spot_1m`, `rest_option_chain_1m`) is what returns almost
nothing but test assertions and one operator-console string.

**So the dangerous grep is the NEW wire name, and §12.8(a) told the next
session to trust exactly that one.** The REJECT row it added is still right in
substance (do not leave a reader pointed at a frozen table); its stated method
was wrong and is replaced: **find readers by the MODULE/CONSTANT path, never by
the table literal.**

### (b) ⚠ §12.8(c) cited a COMMENT; the conclusion was right for a weaker reason

§12.8(c) keeps `SPOT_1M_REST_INDICES` on the grounds that
`dhan_live_universe.rs:212` is the live-universe fallback. **Line 212 is a
comment.** That file never imports the constant.

The real mechanism is two files away and is stronger than the one cited:
`dhan_feed_stack.rs::hardcoded_index_universe()` maps the constant into
`Vec<SubscribeInstrument>`, `main.rs` passes it as `index_universe`, and
`dhan_live_universe::select_live_universe` returns it when the master artifact
is `None`.

**And the constant cannot be deleted at all without failing the build**, which
is the decisive reason §12.8(c) missed: `crates/common/src/constants.rs` carries
two `const _: () = assert!(...)` pins on it —
`SPOT_1M_REST_LADDER_JITTER_SLOTS == SPOT_1M_REST_INDICES.len()`, and
`CHAIN_1M_UNDERLYINGS` as its SID prefix. **KEEP stands; the evidence is
replaced.**

### (c) ⚠ DECISION CHANGED — RE-POINT the liveness alarm, do NOT retire it

§12.8(b) offers "retire or re-point". A session note then chose RETIRE on the
grounds that `dhan-no-ticks-flowing` already covers it and nothing is lost.
**Measured, that is false — retiring doubles the detection latency on the one
failure class it exists for:**

| alarm | metric | eval x period | time to page |
|---|---|---|---|
| `market-hours-liveness-missing` | `tv_rest_1m_fire_heartbeat` | 5 x **60 s** | **~5 min** |
| `dhan-no-ticks-flowing` | `tv_dhan_feed_last_tick_age_secs` | 2 x 300 s | ~10 min |
| `dhan-live-lane-down` | `tv_dhan_feed_stack_up` | 2 x 300 s | ~10 min |
| `app-log-ingestion-silent` | `IncomingLogEvents` | 3 x 300 s | ~15 min |

The liveness alarm is **the only 60-second-period alarm in the entire gated
set**. Both are `treat_missing_data = "breaching"` and both sit in the same
`ALARM_NAMES` gate, so coverage is equivalent and only latency differs.

**The re-point costs nothing and keeps the 5 minutes.**
`tv_dhan_feed_last_tick_age_secs` is published on the 30-second silence timer
(`SILENCE_SCAN_INTERVAL_SECS = 30`), unconditionally and before the
market-hours gate, and it is already EMF-selected. So the change is a
`metric_name` swap with `period = 60` and `evaluation_periods = 5` UNCHANGED —
the same shape this alarm's own header records performing twice before
(2026-07-13 SLO score, 2026-07-15 Groww bridge).

The two alarms then become complementary rather than duplicative: the
re-pointed one is a 5-minute **missing-data** detector (the exporter or the
process stopped publishing at all), and `dhan-no-ticks-flowing` stays the
10-minute **stale-data** detector (the gauge is climbing).

### (d) 🆘 THE BLOCKER §12 NEVER NAMED: the 15:41 cross-verification is a BLOCKING BOOT FLOOR for all sixteen sockets

This is the finding that changes the shape of the work, and it is verified in
source at `dhan_feed_stack.rs`, in the block whose own comment reads
*"the verification floor"*:

```rust
let Some(crossverify) = spawn_daily_crossverify(&params.main_feed_instruments) else {
    error!( ... "REFUSING to open any socket ..." );
    report_unfolded_wal_frames(&params.wal_replay_live_feed, "crossverify_deps_missing");
    return;
};
```

`spawn_daily_crossverify` returns `None` unless `install_crossverify_deps` ran
at boot, and that call site constructs `DhanLiveCrossverifyConfig` — a type in
the module the removal deletes. **So the implementer is forced to touch it, and
the obvious edit makes `run_dhan_feed_stack` return before any dial.**

Both gates are OPEN in production today (`dhan_enabled = true` in base and
production config, `TICKVAULT_DHAN_LIVE_FEED=1` in the systemd unit), so this
is a live path. The consequence of getting it wrong is **zero ticks, zero
depth, all sixteen sockets dark for the session** — the precise opposite of the
standing no-tick-loss mandate.

The code comment records WHY the refusal is real: until 2026-08-11 this block
called the comparator and discarded the result one line below a comment
asserting the check was blocking. Both halves were false, and the lane opened
all sixteen sockets while capturing data it had no way to verify.

**Therefore removing the cross-verifier is a REDESIGN of the live lane's boot
contract, not a deletion, and the first question is what replaces the
verification floor — not which files to delete.** §12.8(e) already records that
after this removal **nothing anywhere compares captured data against any
external record**; this section adds that the lane is currently built to refuse
to run in that state.

### (e) ⚠ The paper order book loses its only mark producer, silently

`mark_forward(` has exactly **two** production call sites, both in
`dhan_cadence_executor.rs` (the spot close and the chain leg price). Everything
else is `benches/` or `tests/`.

The silent half is the sharp part. `order_runtime.rs` has three arms for a
closed mark channel, including a producer-less-boot `warn!` — **all three
require the channel to CLOSE.** The sender is *moved* out of `main`'s frame
into `spawn_cadence_scheduler`; delete that call and the binding stays alive in
`main` for the process lifetime, so the channel never closes, the receiver
blocks forever, and there is **no log line, no counter and no page**. Setting
the forwarder to `None` reaches the same place by a different route (the REST
stack leaks a dummy sender on purpose so the arm idles).

With `[order_runtime] enabled = true` and `paper_fill = true`, the paper book
and the daily-loss halt run permanently unmarked and report healthy. That is
the false-OK class rule 11 forbids, and no existing gate catches it.

### What §12.9 does NOT change

The operator's directive; the KEEP classes (auth REST, instrument identity
REST); the REMOVE classes; the order-side carve-out; the SEBI never-delete
rule; and §12.4's honest loss, which is confirmed and widened rather than
softened.

### The reusable half

§12.8's own closing paragraph says three of its seven findings *"share one
shape: a name that describes what something was called, not what it does now"*
— and then two of its own items repeated that shape one level up. §12.8(a)
reasoned about grep behaviour from the table names without running the grep,
and §12.8(c) cited a line number without checking whether the line was code.
**Mapping the manifest before the code was the right instinct; the step it was
missing is that a claim about what a COMMAND returns has to be made by running
the command, and a claim about a LINE has to be made by reading the line.**

## What a PR that violates §12.9 looks like (REJECT)

- Finds readers by grepping the wire table names (`rest_spot_1m`,
  `rest_option_chain_1m`, `rest_option_contract_1m`) — that grep is near-empty
  by construction and will miss every live query builder.
- Deletes `SPOT_1M_REST_INDICES` (two `const` asserts and ~14 non-REST
  consumers; the build fails).
- RETIRES `market-hours-liveness-missing` instead of re-pointing it, or
  re-points it while changing `period` or `evaluation_periods` (that is the
  5-minute detection this section exists to keep).
- Removes the cross-verifier without deciding what replaces the verification
  floor — a naive deletion makes the live lane refuse to open any socket.
- Deletes the cadence scheduler without giving `mark_forward` a home, or
  relies on the producer-less `warn!` to report it (that arm cannot fire on
  this path).

---

# §12.10 — SCOPE NARROWED 2026-09-16: two items only, and the verification floor is REMOVED rather than replaced

> **Authority:** this section NARROWS §12.0's directive and RESOLVES the blocker
> §12.9(d) raised. It is recorded BEFORE any code change, per the
> rule-file-first law. §12, §12.8 and §12.9 stand as the manifest and its
> corrections; where their SCOPE conflicts with this section, this section wins.

## §12.10.0 The verbatim operator demand (preserve EXACTLY, typos included)

> "Bro just remove per minute price falls and 3.41 pm accuracy check alone dude okay"

Given in DIRECT response to a report that laid out §12's disposition as three
REMOVE classes — **MARKET DATA** (the per-minute `charts/intraday` spot pull,
`optionchain`, `expirylist`), **VERIFICATION** (the 15:41 cross-check), and
**DEAD** (`ip_verifier`, `ip_monitor`, two unreferenced constants) — alongside
the KEEP classes and the §12.9(d) blocker. The operator selected two of the
three and wrote **"alone"**, which is the narrowing.

Reaffirmed in the next message, after the blocker was put to him in full:

> "So once everything is entirely fi ed and resolved then this will be merged and deployed right dude"

## §12.10.1 What this SELECTS and what it DROPS

| §12.2 class | §12.10 disposition |
|---|---|
| **MARKET DATA** — `POST /v2/charts/intraday` (spot-1m), `POST /v2/optionchain`, `POST /v2/optionchain/expirylist` | **REMOVE** — "per minute price pulls" |
| **VERIFICATION** — the 15:41 `charts/intraday` compare in `dhan_live_crossverify.rs` | **REMOVE** — "3.41 pm accuracy check" |
| **DEAD** — `ip_verifier.rs`, `ip_monitor.rs`, `DHAN_CHARTS_HISTORICAL_PATH`, `DHAN_NSE_HOLIDAY_CROSS_CHECK_URL` | **OUT OF SCOPE** — "alone". These have zero production call sites and cost nothing to keep; deleting them is free but was not asked for, and a removal PR that widens its own scope is the smuggling this file's REJECT lists exist to stop. |
| **AUTH REST** (`generateAccessToken`, `RenewToken`, the minter Lambda) | **KEEP** — unchanged (§12.1: the socket URL embeds the JWT; removing it dials nothing) |
| **INSTRUMENT IDENTITY REST** (Dhan master CSV, niftyindices constituents) | **KEEP** — unchanged (§12.1: `ParsedTick` carries no symbol, strike, expiry, leg or lot size) |
| **ORDER SIDE**, QuestDB, Telegram, AWS SDK | **UNTOUCHED** — unchanged |

## §12.10.2 ⚠ The one genuine ambiguity, decided rather than left open

"Per minute price pulls" reads two ways, and the difference is a real fork:

| Reading | What it removes | Consequence |
|---|---|---|
| NARROW — the spot leg only | `fetch_spot` | the cadence scheduler SURVIVES to keep firing the chain leg; ~15,600 lines stay |
| **WIDE — the per-minute market-data trio** (taken) | `fetch_spot` + `fetch_chain` + `fetch_expiry_list` | `CadenceExecutor` declares **exactly these three methods** (§12.8(d)), so the trait has no methods left and the scheduler becomes unreachable |

**The WIDE reading is taken**, for two reasons stated so they are checkable:
(a) the operator's selection was of the CLASS as presented, and the MARKET DATA
class named all three endpoints in the message he answered; (b) the option-chain
response is literally a per-minute price pull — it returns LTP, bid/ask, OI and
greeks per leg — so excluding it would leave "price pulls" running under a
different file name.

Narrowing back to spot-only remains available and is a smaller change, not a
larger one; it needs its own dated line here.

## §12.10.3 THE VERIFICATION FLOOR — removed, not replaced, and the cost is stated

§12.9(d) recorded the blocker: `run_dhan_feed_stack` REFUSES to open any socket
unless `spawn_daily_crossverify` returns `Some`, and the code's own comment
calls that floor BLOCKING because *"the main feed has no snapshot-on-subscribe
and no sequence number, so packet loss is invisible at the protocol level and
this comparator is the only ground truth the lane has."* §12.9 closed with
*"the first question is what replaces the verification floor — not which files
to delete."*

**The answer is that NOTHING replaces it, and the floor is removed with the
comparator it gates on.** This is not a shortcut around the blocker; it is the
only coherent reading of the instruction:

1. A refusal floor that gates on a component the operator has ordered removed
   cannot stand. Keeping it means the lane refuses to open all sixteen sockets,
   every session, forever — the precise failure §12.9(d) warned about.
2. Gating the floor on something ELSE would be inventing a boot precondition
   the operator did not ask for, on the live trading lane, in a removal PR.
   That is worse than either option, and it is outside this section's scope.

**Therefore, binding on the removal PR:**

- The `spawn_daily_crossverify` binding, its `else` arm, and the
  `report_unfolded_wal_frames(.., "crossverify_deps_missing")` call are deleted
  **together**, so `run_dhan_feed_stack` proceeds to plan and dial.
- **The OTHER refusal floors in the same function are UNTOUCHED.** The WAL
  floor in particular stays exactly as it is. Removing one floor is authorized;
  weakening the boot contract generally is not.
- Every downstream use of the `crossverify` binding is removed with it — a
  binding deleted while a later `.await` on it survives does not compile, and a
  compile error is the cheap failure here; the expensive one is a lane that
  dials nothing.

## §12.10.4 ⚠ What is LOST (Rule 11 — no false-OK)

§12.4 and §12.8(e) already state this and it is repeated here because it is the
whole cost of the section:

**After this change there is ZERO mechanism anywhere in this workspace that
compares captured market data against any external record.** An exhaustive
search found no other comparator: `tf_consistency_boot` recomputes our own
timeframes from our own candles, `rest_candle_fold` is a disabled writer,
`volume_semantics_probe` is QuestDB-only with zero callers, and every
cross-broker comparator was deleted in 2026-07-15 and 2026-08-21.

The India feed carries **no sequence number and no snapshot-on-subscribe**, so
nothing else can answer *"are the numbers right"* — only *"did the machinery
run"*. What survives answers the second question only, and must never be quoted
as answering the first:

| Survives | Answers |
|---|---|
| `dhan-no-ticks-flowing` (`tv_dhan_feed_last_tick_age_secs`) | is data arriving at all |
| the `dropped == spilled` equality on both loss families | did we keep what we received |
| `tv_aggregator_tick_refused_total` | are the vendor's timestamps inside the session |
| `tv_dhan_feed_depth_total{outcome="ghost"}` | is the vendor honouring an unsubscribe |

`websocket-connection-scope-lock.md` states that a non-zero `compared` is *"the
ONLY evidence this repository can offer that the feed works"*. **That evidence
source ends here**, and no claim that the feed is verified may be made after it.

Also lost, and smaller: `rest_spot_1m`, `rest_option_chain_1m`,
`rest_option_contract_1m`, `rest_fetch_audit` and `dhan_rest_1m_tape` stop
receiving rows. The TABLES and their history are RETAINED (§12.6 forbids
deleting rows); only the writers go.

## §12.10.5 Binding requirements carried forward (each is a REJECT if missed)

These are §12.8's and §12.9's findings, restated as obligations on the removal
PR rather than as observations:

1. **Find readers by the MODULE/CONSTANT path, never the wire table name**
   (§12.9(a)). The wire names return almost nothing; the legacy constant names
   appear in **29** files.
2. **RE-POINT `tv-<env>-market-hours-liveness-missing`, do not retire it**
   (§12.9(c)). All three producers of `tv_rest_1m_fire_heartbeat` are inside the
   removal set, and the alarm is `treat_missing_data = "breaching"` — so a
   naive deletion pages **every gated market window, every trading day,
   forever**, and a muted alarm silently disables a real liveness signal. The
   swap is `metric_name` only: `period = 60` and `evaluation_periods = 5` stay,
   because this is the only 60-second-period alarm in the gated set and its
   ~5-minute detection is what the re-point exists to keep. Its gate membership
   in the market-hours Lambda's `ALARM_NAMES` must move in lockstep.
3. **`SPOT_1M_REST_INDICES` is KEPT** (§12.9(b)). Its name says REST; it is the
   live-universe fallback via `hardcoded_index_universe()`, and two
   `const _: () = assert!(...)` pins fail the build on its deletion.
4. **`mark_forward` must not be orphaned silently** (§12.9(e)). Its only two
   production call sites are in the cadence executor, and every "no mark
   producer" arm in `order_runtime.rs` requires the channel to CLOSE — which a
   sender still owned by `main.rs`'s frame never does. A removal that leaves the
   paper book unmarked and reporting healthy is the false-OK class this file
   forbids.
5. **Retire every alarm, metric filter and EMF selector entry whose producer is
   deleted, in the SAME change.** A filter with no emit site reads permanently
   green — the `ws-reinject-01` / `tick-conserve-01` precedent, retired twice.
6. **Re-home a DDL caller for every RETAINED table**, or a future wipe leaves
   readers erroring on "table does not exist" instead of returning empty
   (§12.8(g)).
7. **Decide the retention question explicitly** (§12.8(f)): the live names sit
   in `DAY_PARTITIONED_TABLES`, and `rest_option_chain_1m` /
   `rest_option_contract_1m` are `MarketData` at a **15-day** window — so
   retained history leaves local disk after 15 days. Moving them to the exempt
   list is an operator decision, not a consequence of this section.

## §12.10.6 What a PR that violates §12.10 looks like (REJECT)

- Removes the DEAD class, the AUTH REST, the instrument-identity REST, the
  order-side surface, `dry_run`, or the §28 frozen area under cover of this
  narrowing — "alone" is the operative word.
- Keeps the crossverify boot floor while deleting the comparator (zero sockets),
  or gates that floor on a newly-invented precondition.
- Weakens or removes the WAL floor, or any other refusal floor, in the same
  change.
- Deletes a SEBI or audit table row, or DROPs any retained table.
- Retires the liveness alarm, or re-points it while changing `period` or
  `evaluation_periods`.
- Deletes `SPOT_1M_REST_INDICES`.
- Lands with `mark_forward` unproduced and no counter, log or config change
  saying so.
- Claims the feed is verified, or cites a `compared` count, after this lands.

## §12.10.7 — MEASURED 2026-09-16: the manifest, verified in source before any code moved

Eight parallel mapping passes, every row re-verified by reading the cited
line. This is the evidence behind §12.10.5, and it CHANGES two of those
requirements rather than merely illustrating them.

### (a) ⚠ THE SILENT ONE — `mark_forward` is worse than §12.9(e) stated, and the fix is one line

§12.9(e) said the paper book "loses its only mark producer, silently". The
ownership chain is now proven end to end, and the silence is total:

| Step | Site |
|---|---|
| channel created (gated on `order_runtime.enabled`) | `main.rs:693-696` |
| the ONE `Sender`, wrapped — never cloned anywhere | `main.rs:704-708` |
| bound as `order_runtime_mark_forwarder` inside `async_main` | `main.rs:689` |
| **moved by value into the cadence spawn — the ONLY consumer of that binding** | `main.rs:2422` |
| receiver arm fires only when EVERY sender is dropped | `order_runtime.rs:1333` |
| the "no live mark producer" `warn!` | `order_runtime.rs:1366-1374` |

Delete the spawn at `main.rs:2410-2425` and the binding is never moved out.
It lives in `async_main`'s frame until the process ends, so the channel
**never closes**, `recv()` pends forever, and the arm at `:1366` — the one
written for exactly this condition — **cannot fire**. No warn, no error, no
counter. `unused_variables` is a warning, and `main.rs` denies only the
clippy print/unwrap/expect lints, so nothing fails the build either.

**The contrast is the tell, and it is what makes this a real trap:**
`[cadence] enabled = false` DOES close the channel, because
`cadence_boot.rs:108-111` returns `None` **before** the by-value parameter is
consumed — so the config-off path is LOUD and the code-deletion path is
SILENT. The two look identical from outside and behave oppositely.

**What actually breaks:** marks go **STALE, not zero and not an error**.
`RiskEngine::update_market_price_in_segment` (`risk/engine.rs:567`) has exactly
one production caller (`order_runtime.rs:1587`), so `market_prices` keeps its
last value forever, `total_unrealized_pnl` freezes, and
`evaluate_daily_loss_halt` (`engine.rs:639`) decides on a stale price
indefinitely. Pending `PAPER-n` orders never fill — the filler is mark-driven.
**There is NO alternative producer**: `SpotPriceStore` has no wiring into
`MarkUpdate` or the risk engine, and `update_market_price` has zero production
callers. `[order_runtime] enabled = true` and `paper_fill = true`
(`config/base.toml:860-861`), so this is live.

**BINDING — the fix is to drop the binding explicitly, not to invent a
producer.** At the point the cadence spawn is removed, `main.rs` must
explicitly drop `order_runtime_mark_forwarder` so the channel CLOSES and the
existing `order_runtime.rs:1366` warn fires. That converts a silent stall into
the loud, already-written, already-tested signal the code was designed around.
Wiring a NEW mark producer from the tick drain is real work on the order path
and is **out of this section's scope**; leaving the forwarder undropped is a
REJECT.

### (b) Depth loses its FALLBACK — not its source, and the dead branch must go with it

§12.3 is CONFIRMED for the per-minute steering path: `load_depth_candidates`
(`dhan_depth_universe.rs:1090`) opens with `read_contract_artifact` and returns
`Vec::new()` on failure — it never queries the chain.

But `load_depth_universe` (`:1244`) DOES query `rest_option_chain_1m` via
`build_depth_candidate_query` (`:813`), and it is reached at
`dhan_feed_stack.rs:10161` as the **`None` fallback** when
`load_depth_universe_from_master` (`:10151`) cannot read the master artifact.
Its own error text reads *"depth-20 and depth-200 will open ZERO sockets this
session"*.

So: on a morning when the daily master rider had a bad night, depth currently
falls back to the chain table and still dials. After removal that query bounds
on `ts >= today` against a table nothing writes, returns empty, and **depth
opens zero sockets** — the same outcome the fallback exists to prevent.

**BINDING:** the fallback branch at `dhan_feed_stack.rs:10159-10163` is deleted
WITH the leg. A fallback that can only ever return empty is a dead monitor
written in code, and leaving it means a silent "fell back, got nothing" path
where an honest "the master artifact is unreadable" error belongs.

### (c) Two RAM structures become producer-less — recorded, not fixed

| Structure | After removal |
|---|---|
| `pipeline::chain_snapshot` registry | **no producer AND no consumer.** Sole producer `option_chain_1m_boot.rs:802` (via `publish_chain_moneyness_snapshot`, called from `:2061` and `dhan_cadence_executor.rs:1089`); sole production reader `cadence/assembly.rs:353,465`. Both sides are inside the removal set. The MODULE stays — `chain_day_store` uses its types. |
| `pipeline::chain_day_store` | **installed at boot, never written, read only for gauges.** Installed `market_ram_store_boot.rs:307`; sole writer `option_chain_1m_boot.rs:800`; readers `market_ram_store_boot.rs:599` (rehydrate) and `:782` (`tv_ram_store_chain_minutes_resident`). |

This is the `spot_bar_store` shape CLAUDE.md already records — *"allocated at
boot, never written, and read only to publish residency gauges."* Both are
recorded here so the next reader does not mistake a flat gauge for a defect.
Neither is fixed in the removal PR: deciding whether to stop installing them is
a separate change.

### (d) Exactly ONE alarm dies RED. Everything else dies green.

| | |
|---|---|
| **RED** | `tv-<env>-market-hours-liveness-missing` (`market-hours-liveness-alarm.tf:173`). All **three** producers of `tv_rest_1m_fire_heartbeat` are inside the removal set (`spot_1m_rest_boot.rs:2370`, `:3146`, `dhan_cadence_executor.rs:605`), and it is `treat_missing_data = "breaching"` (`:193`) and gate-armed as the **first** entry of the market-hours Lambda's `ALARM_NAMES` (`:357`). Deleting the producers pages every gated window, every trading day, forever. §12.10.5 #2 stands: **re-point `metric_name` only**, keep `period = 60` (`:188`) and `evaluation_periods = 5` (`:182`). |
| **GREEN** | 4 metric-filter alarms (`spot1m-01-escalation` `error-code-alarms.tf:403`, `chain-02-escalation` `:416`, `chain-01` `:430`, `chain-04-warmup` `:448`), plus `ws-gap-03-xverify-vacuous` `:756` and `-failed` `:766` — whose producers are `dhan_feed_stack.rs:13916,13930,14100`, inside the crossverify path being removed. 12 EMF selector entries and 12 dashboard widgets lose their producers. |

Every one must be retired in the SAME change. A filter with no emit site reads
permanently green, which is the `ws-reinject-01` / `tick-conserve-01` class
this repository has already retired twice.

**Recorded because it inverts an assumption:** the cross-verification's own
four metrics (`tv_dhan_live_xverify_{runs,findings,query_failures,audit_rows_discarded}_total`)
and its error code `DHAN-LIVE-XVERIFY-01` are in **no** EMF selector and **no**
alarm. The only ground truth the lane has was never itself monitored.

### (e) Hand-edits in surviving files (module deletion is not enough)

| Site | What |
|---|---|
| `main.rs:2410-2425` | the cadence spawn — plus the explicit forwarder drop, per (a) |
| `main.rs:2787` / `:2809` | `install_crossverify_deps` + `DhanLiveCrossverifyConfig::default()` |
| `main.rs:3814` | `ensure_dhan_live_crossverify_tables` |
| `main.rs:4201-4206` | the boot report's `spot_1m_enabled` / `chain_1m_enabled` `\|\|` operands |
| `main.rs:4359` | `notify_cadence_shutdown()` |
| `dhan_feed_stack.rs:12290` + `:13566` | the crossverify boot floor and `spawn_daily_crossverify` |
| `dhan_feed_stack.rs:10159-10163` | the depth fallback, per (b) |
| `dhan_rest_stack.rs:1036-1081` | the legacy spot/chain/probe spawn gates |
| `config.rs:3501-3505` | the `cadence.enabled` ⟂ `spot_1m_rest.enabled \|\| option_chain_1m.enabled` mutual exclusion |

`crates/app/src/cadence_escalation.rs` imports the edge trackers from BOTH boot
files and belongs to the removal set. `dhan_live_crossverify.rs:1814` calls
`spot_1m_rest_boot::fetched_at_ist_nanos_now` — both sides are being removed, so
nothing needs re-homing there.

### (f) Retention is a LOCKSTEP requirement, not a follow-up

`crates/storage/tests/partition_retention_coverage_guard.rs` extracts every
`const …_TABLE…: &str` in `crates/storage/src` and asserts each appears in
`partition_manager.rs`. So deleting a table constant **requires** deleting its
literal from the retention lists in the same change, and vice versa — the guard
fails either way round. `partition_manager.rs:932-935` separately enforces that
no name is in both an exempt list and a partitioned list.

The §12.10.5 #7 decision, with the measured windows: `rest_spot_1m` (DAY,
`Standard`, **90d**), `rest_fetch_audit` (DAY, `Standard`, 90d),
`dhan_rest_1m_tape` (DAY, `Standard`, 90d), `rest_option_chain_1m` (DAY,
`MarketData`, **15d**), `rest_option_contract_1m` (DAY, `MarketData`, 15d).
Retained chain history therefore leaves local disk after 15 days. Moving them to
`RETENTION_EXEMPT_TABLES` is an operator decision and is NOT taken here.

`ensure_option_contract_1m_rest_table` already has **zero** production callers
(`option_contract_1m_rest_persistence.rs:192`) — that table is orphaned today,
before this change.

### (g) One reader is left pointed at a frozen table

`[rest_candle_fold]` is `enabled = false` (`config/base.toml:929`) and its
`main.rs` read sites (`:2944, :3901, :3928, :3934, :3939`) SURVIVE — but what it
folds is `rest_spot_1m` bars. After removal it is a disabled reader of a table
nothing writes. §12.6's REJECT row ("Removes a WRITER and leaves a READER
pointed at the now-frozen table") applies: it must be removed or explicitly
recorded as inert in the same change.

`[cross_verify]` in `config/base.toml:649-680` has **no Rust consumer at all**
(stated at `:645-646`) — it is already dead config and is not load-bearing
either way.

### (h) Honest scale

`dhan_cadence_executor.rs` 1,626 + `spot_1m_rest_boot.rs` 5,260 +
`option_chain_1m_boot.rs` 4,242 + `crates/core/src/cadence/` 8,558 ≈ **19,700
lines of `src/`**, before the storage modules, the crossverify pair, the guards
and the terraform. `CadenceExecutor` declares exactly three methods
(`cadence/executor.rs:291,298,309`) and all three are the removed legs, which is
why the scheduler becomes unreachable rather than merely quieter.

### (i) What did NOT change

The operator's directive; the KEEP classes; the DEAD class staying out of scope;
the SEBI never-delete rule; §12.10.3's decision that the verification floor is
removed rather than replaced; and §12.10.4's loss statement, which this pass
confirms and widens — the comparator was the only external ground truth AND it
was itself unmonitored.

## §12.10.8 — MEASURED 2026-09-16 (same pass): three findings that CHANGE §12.10.5, not merely illustrate it

### (a) §12.10.5 #1 named ONE surviving reader. There are FIVE.

Found by the module/constant path, exactly as §12.9(a) prescribes. Every one
survives the removal and every one then reads a table nothing writes:

| Reader | Site | Behaviour on the frozen table |
|---|---|---|
| `market_ram_store_boot.rs` (chain rehydrate) | `:58` import, `:435` `FROM {OPTION_CHAIN_1M_TABLE}` | **silent** — parses to an empty vec, records 0 rehydrated minutes, indistinguishable from "market closed" |
| `rest_candle_fold.rs` | `:114` import, `:1246`, `:1260` | **silent** — no SIDs discovered, no catch-up fold, not counted a failure |
| `tf_consistency_boot.rs` | `:90` import, `:858` | **downgrades an alarm** — with zero spot rows the verdict becomes `NoData` (Info) instead of `Blind` |
| `feed_scoreboard_boot.rs` | `:69` import, `:2444`; plus a LITERAL `rest_fetch_audit` read at `:2431` | **silent** — percentiles emit the `-1` no-sample sentinel, digest renders "no data" |
| `dhan_depth_universe.rs` | `:46` import, `:828` | **loud** — `record_depth_failure("empty_selection")` + *"depth-20 and depth-200 will open ZERO sockets this session"* (this is the (b) fallback) |

**Four of the five fail SILENTLY.** None crashes; none assumes rows exist. The
risk is zero-coverage that reads exactly like a quiet market — which is the
false-OK class, arriving five times at once.

**Also outside the Rust constant path entirely**, and therefore invisible to any
constant-rename: `crates/aws-lambdas/src/operator_control_commands.rs:50-54,68,106-111`
(SSM diagnostic SQL), `operator_control_console.html:202` (the console's DEFAULT
query is `SELECT * FROM rest_spot_1m ORDER BY ts DESC LIMIT 50`), and
`operator_control_action_commands.rs:44,51,88,163` (the wipe and SEBI-protect
allowlists, which name all five wire names AND the three crossverify tables).
The console default must not be left pointing at a dead table.

### (b) The error codes do NOT split the way a file-scoped reading suggests

`error_code_paging_filter_drift_guard.rs` fails any coded terraform filter whose
code has **zero** production emit sites. So the four filters
(`error-code-alarms.tf:403, 416, 430, 448`) and the emit sites must move in
lockstep. The fate of each code, after resolving every "surviving" site against
the actual removal set:

| Code | Verdict | Why |
|---|---|---|
| `CHAIN-01`, `CHAIN-03`, `CADENCE-01/02/03/05`, `DHAN-LIVE-XVERIFY-01` | **dies entirely** | every emit site is inside the set |
| `SPOT1M-01` | **dies entirely** | its one "surviving" site is `cadence_escalation.rs:422,529` — which imports the edge trackers from both boot files and is itself in the set |
| `CHAIN-02` | **dies entirely** | same: `cadence_escalation.rs:469,558` |
| `CHAIN-04` | **verify before deleting** | its surviving site is `dhan_rest_stack.rs:1088`, inside the chain-probe block the removal also takes (`:1074-1088`) |
| `SPOT1M-02` | **SURVIVES — must NOT be deleted** | `option_contract_1m_rest_persistence.rs:208,250,318,331`, a module outside the set |

The last row is the one a file-scoped sweep gets wrong in the expensive
direction: deleting `SPOT1M-02` breaks a module that is not being removed.

Two further lockstep guards: `error_code_rule_file_crossref.rs:184` requires
every surviving variant to be mentioned in `.claude/rules/**` or
`docs/error-runbooks/**` — so deleting a variant means deleting its mentions,
and keeping one means keeping them. `runbook_cross_link_guard.rs:102` requires
every repo path cited INSIDE a runbook to resolve, so deleting a source file
breaks any runbook that names it.

### (c) THREE xverify alarms, not two — and an exact-count guard sits on them

§12.10.7(d) listed `ws-gap-03-xverify-vacuous` and `-failed`. There is a third:
**`ws-gap-03-xverify-diverged`** (`error-code-alarms.tf:791-798`, pattern
`$.source = "xverify_diverged"`). All three producers are
`dhan_feed_stack.rs:13916, 13930, 14100`, inside the removed path.

`crates/common/tests/cloudwatch_app_alarms_wiring.rs:2882,2894` asserts an
**exact count** of ws-gap-03 alarms, and
`crates/aws-lambdas/tests/alarm_phrase_coverage_guard.rs:9-10` maps alarm names
to Telegram phrases. Both fail unless the count and the phrase map move in the
same change.

### (d) Good news, verified: the boot floor orphans NOTHING

The binding from the floor is used exactly ONCE after `dhan_feed_stack.rs:12290`
— at `:12307`, `let _crossverify = crossverify;`, a hold-to-prevent-drop that is
never read again anywhere in `:12307-13427`. So §12.10.3's deletion is clean:
there is no later `.await` to strand.

The six refusal floors of `run_dhan_feed_stack`, in source order, with the one
being removed marked:

| # | Floor | Guard | `return` |
|---|---|---|---|
| 1 | plan-build failure | `:12213` | `:12228` |
| 2 | exclusivity — `rest_fold_writes_dhan_candles` | `:12257` | `:12268` |
| 3 | **verification (REMOVED)** | `:12290` | `:12303` |
| 4 | capture / WAL floor | `:12314` | `:12325` |
| 5 | token-manager / client_id | `:12363` | `:12374` |
| 6 | dual-instance lock | `:12386` | `:12397` |

Five floors remain and are UNTOUCHED, per §12.10.3. **Floor 2's message text at
`:12263-12264` names the cross-verification** and must be re-worded rather than
left asserting a check that no longer exists.

### (e) One naming correction, so the next reader is not misled

This file, the terraform and the Telegram copy call it the **15:41** check;
the code computes `RUN_SECS_OF_DAY_IST = SESSION_CLOSE_SECS_OF_DAY_IST + 60`
(`dhan_live_crossverify.rs:132`) and its own comments say **15:31**. The
operator's phrase is "3.41 pm", so 15:41 is the name used throughout §12; the
literal minute follows `TICK_PERSIST_END_SECS_OF_DAY_IST` and is not a constant
anyone should quote from memory. Recorded because a wrong minute in a runbook is
the copy-pasteable-claim class this file already records once.

### (f) A fixture that will break, and is easy to miss

`spot_1m_rest_boot.rs:4932-4953` carries a `crossverify_day_window` byte-equality
probe that reuses the cross-verification's own request shape as its fixture and
reads a `crossverify` local at `:4949`. Both sides are in the removal set, so it
goes with them — but it is the kind of cross-module fixture a per-file deletion
walks past.

---

## §12.11 — RESOLVED 2026-09-17: §12.10.5 #6's DDL re-homing is satisfied by REMOVING the readers, not by creating writer-less tables

> **This section RESOLVES a binding requirement differently from the way it is
> worded, and is recorded BEFORE the code, per the rule-file-first law.** It
> authorizes nothing new; it records a decision inside work the operator already
> authorized (§12.10.0), and it names what the alternative would have cost.

### What §12.10.5 #6 says, and the premise it rests on

> "**Re-home a DDL caller for every RETAINED table**, or a future wipe leaves
> readers erroring on 'table does not exist' instead of returning empty
> (§12.8(g))."

§12.8(g) states the premise in as many words: *"`ensure_spot_1m_rest_table`,
`ensure_option_chain_1m_table` and `ensure_rest_fetch_audit_table` are called
only from `cadence_boot.rs:158,171,177` and the two boot modules."* That
sentence assumes the ensure fns SURVIVE the removal and only lose their callers.

**They do not.** The four persistence modules were deleted whole —
`spot_1m_rest_persistence.rs`, `option_chain_1m_persistence.rs`,
`rest_fetch_audit_persistence.rs` and `dhan_live_crossverify_persistence.rs` —
because each held its writer, its DDL and its table constant in one file. A
workspace `grep` for `fn ensure_spot_1m_rest_table` now returns **zero**. So
"re-home a caller" is not an edit; it is *resurrect a CREATE TABLE for a table
nothing will ever write again*, and that is a different decision deserving a
different answer.

### The decision: satisfy the PURPOSE, which is "no reader left erroring"

The requirement's stated purpose is the `or` clause — do not leave readers
erroring. Two shapes satisfy it:

| | (a) create the empty table | **(b) remove the readers** |
|---|---|---|
| Reader gets | `0 rows` | nothing — the query is gone |
| What that reads as | *"the leg ran and captured nothing today"* | *"there is no leg"* |
| Monitors | `feed_scoreboard_boot`'s REST arm reports a measured zero **every day, forever** | the arm goes with the leg |
| New code | 3 resurrected CREATE TABLE statements + a boot caller | none |

**(b) is taken.** (a) manufactures the exact misreading this repository has
already paid for, and the precedent is dated, in-repo, and about one of these
very tables.

### The precedent that decides it — `operator_control_commands.rs`, 2026-09-03

`rest_option_contract_1m` reached this state one removal earlier (its DDL
entry point lost its last caller when the 2026-08-21 Groww removal deleted
`groww_contract_1m_boot`). The house response is recorded at that file's own
docblock and it was to **delete the queries, not create the table** — with
two measured reasons:

- **MEASURED on the box:** `SELECT count() FROM rest_option_contract_1m`
  returned `table does not exist`, and QuestDB logged **61 errors in 30
  minutes** naming it, about once a minute, for a leg with no writer.
- **The larger half, in that docblock's own words:** `curl -f` swallowed the
  400, the field arrived EMPTY, and the console rendered a blank "contracts"
  bar — *"which reads as 'the per-contract leg captured nothing today' when
  the truth is 'there is no per-contract leg'. An operator cannot tell a
  broken leg from an absent one."*

An empty table produces that second failure by construction and removes the
first, which is the worse trade: the log noise is a nuisance an operator
notices; a confidently blank chart is a false-OK an operator believes.

### What this obliges, and it is MORE work than the table would have been

Removing the readers is the larger job and every one is named here so none is
quietly skipped:

| Reader | Table | Disposition |
|---|---|---|
| `feed_scoreboard_boot.rs` — the REST-leg digest arm | `rest_fetch_audit`, `rest_spot_1m` | **REMOVE** the arm; a permanently-zero REST section in the daily scoreboard is the dead-monitor class — **DONE 2026-09-17.** The arm, both day queries, `aggregate_rest_leg_day`, the `tv_rest_leg_close_to_data_p99_ms` gauge (LOCAL `/metrics` only, so no alarm or EMF entry is owed), the `main.rs` threading, the `RestLegScoreLine` type + `render_pulls_per_leg` + the two event fields, the `rest_leg_digest_wiring_guard.rs` ratchet and 20 tests are gone; the now-orphaned `SPOT_1M_REST_TABLE` const went with them. Runbook `dual-feed-scoreboard-error-codes.md` §2b carries the dated RETIRED banner, which also corrects §12.9(a)'s "renders 'no data'" — it rendered ABSENCE (`None` → segment omitted), never a fabricated zero. **⚠ What this leaves unwatched:** the daily card no longer answers the operator's 2026-07-13 Quote 2 (*"within how many seconds precisely"*) at all, because there is no per-minute fetch left to time. |
| `dhan_depth_universe.rs` — the boot `None` fallback | `rest_option_chain_1m` | **REMOVE** (already required by §12.10.7(b) — a fallback that can only return empty is a dead monitor written in code) |
| `volume_semantics_probe.rs` | `rest_option_chain_1m` | zero production callers, before and after; recorded, not deleted here — **disposition closed 2026-09-17 in the module header: its QUESTION was settled on 2026-09-09 by the Track 2 monotonicity SELECT (9,879,724 ticks, 157 violations = 0.0016%, from `ticks` alone and needing no second source), and its oracle is now frozen. Prefer the Track 2 shape if the question ever re-opens.** |
| `rest_candle_fold.rs` | `rest_spot_1m` | `enabled = false`; §12.10.7(g) already requires it removed or explicitly recorded inert |
| `operator_control_commands.rs` — `CHAIN_TODAY`, `CHAIN_BY_FEED`, `REST_AUDIT`, `REST_LAT_HOUR`, `REST_LATENCY_SQL` | all three | **REMOVE**, exactly as the 2026-09-03 pair was removed — **DONE 2026-09-17**, and see §12.12 below: this row named FIVE commands and the file had EIGHT of the same shape, so `SPOT_TODAY` / `SPOT_BY_FEED` / `DEDUP_KEYS` were RE-POINTED at the live tables rather than left reading a frozen one. |
| `operator_control_console.html:202` default query | `rest_spot_1m` | **RE-POINT** — a console whose default query errors on open is the first thing an operator sees — **DONE 2026-09-17** (§12.12) |

### §12.12 — 2026-09-17: the operator console's Data tab is RE-POINTED at the live tables, not emptied

**No new authorization is claimed.** §12.11's disposition row above named five
of `operator_control_commands.rs`'s REST-table reads. The file carried
**eight** of the same shape, and the three it did not name —
`SPOT_TODAY`, `SPOT_BY_FEED`, `DEDUP_KEYS` — are the console's **hero
number, its per-broker split, and its schema shield**. A list that names some
reads exactly like a list that audited the file; this is that class again, in
the disposition table itself.

**Why RE-POINT and not REMOVE.** Removing them empties the operator's primary
surface: the hero counter renders `—` forever and the Data tab shows no bars.
Leaving them is worse — every one is scoped to `today()` against a table with
no writer, so each returns a permanent zero, and this file's own
`operator_control.rs` docstring already states the rule that settles it:
*"a zero an operator cannot distinguish from a real outage is worse than an
absent field."* The third option is the one §12.9(c) took for
`market-hours-liveness-missing` in this same removal series, for the same
reason, and is taken here.

| Command | Was | Now |
|---|---|---|
| `SPOT_TODAY` | `count() FROM rest_spot_1m WHERE ts IN today()` | **`TICKS_TODAY`** — `ticks` |
| `CHAIN_TODAY` | `rest_option_chain_1m` | **`DEPTH_TODAY`** — `market_depth`, the other live socket table |
| `SPOT_BY_FEED` | `rest_spot_1m` GROUP BY feed | **`TICKS_BY_FEED`** — `ticks` GROUP BY feed |
| `CHAIN_BY_FEED` | `rest_option_chain_1m` GROUP BY feed | removed (one live by-feed split is the question, not two) |
| `DEDUP_KEYS` | upsert-key count on `rest_spot_1m`, expected **4** | upsert-key count on `ticks`, expected **5** |
| `REST_AUDIT` · `REST_LAT_HOUR` · `REST_LATENCY_SQL` | `rest_fetch_audit` | **REMOVED** — see below |

*(⚠ CORRECTED 2026-12-24: `DEPTH_TODAY` now counts `market_depth_book`. Production has
written depth there since 2026-10-10, so `market_depth` is no longer a live table and
its count read 0 on a healthy day. One row there is one book side of one packet.)*

**The field names MOVE with the queries** (`SPOT_TODAY` → `TICKS_TODAY`). A
re-pointed query under its old name is the stale-name trap §12.8(a) and
§12.9(a) each record: an operator reading "spot" would believe they were
looking at the REST spot leg.

**The dedup expectation moves 4 → 5**, and that is not cosmetic: `ticks` is
`DEDUP UPSERT KEYS(ts, security_id, segment, capture_seq, feed)` — five,
pinned by `questdb_init_script_guard.rs::test_init_script_ticks_ddl_is_final_
schema_with_5_key_dedup`. A re-point that kept the 4 would have shown a red
"DEDUP disabled / schema drift" shield on a perfectly healthy box, every day.

**⚠ What is NOT re-pointed, and why.** `REST_AUDIT`, `REST_LAT_HOUR` and
`REST_LATENCY_SQL` all measured **`close_to_data_ms` — how many seconds after
a minute closed its data arrived.** That question has no surviving equivalent:
there is no per-minute fetch left to time. The live lane's
`tv_dhan_feed_last_tick_age_secs` measures ARRIVAL freshness, which is a
different question, and presenting it as an answer to this one would be the
false-OK this file exists to stop. The console's pull line and latency button
are therefore REMOVED, not replaced.

**⚠ What this leaves unwatched, stated rather than implied:** the console no
longer answers the operator's 2026-07-13 Quote 2 (*"within how many seconds
precisely"*), and nothing else does.

**REJECT:** re-pointing a query while keeping its old field name; keeping the
4-column dedup expectation against `ticks`; presenting tick-arrival age as
minute-close latency; or re-adding any `rest_fetch_audit` read without its
writer coming back first.

#### ⚠ CORRECTED 2026-09-17 (same day, hours later) — it was NINE reads, not eight, and the ninth is the LATENCY tab

The section above opens by correcting §12.11 for naming five reads where the
file had eight. **It then made the same error one level down: the file has
NINE.** The ninth is `LATENCY_COMMANDS[6]` — a `curl` that aggregates
`count()`, `approx_percentile(close_to_data_ms, 0.5)` and `(…, 0.99)` from
`rest_fetch_audit` for `today()`, grouped by `(feed, leg)`, and re-emits each
row as a `RESTLAT_ROW=` line.

**How it was missed, because the mechanism is the reusable part.** The audit
that produced the eight-row table was of the `VIEW`/`FEEDS` command arrays —
the Data tab. `LATENCY_COMMANDS` is a different array serving a different tab,
so it was outside the thing being read, and its query is embedded INSIDE a
shell string rather than named by a `const` a reader would grep. The standalone
`REST_LATENCY_SQL` const WAS found and retired; the identical query inlined
twenty lines above it was not. **A grep for the const name finds the const; only
a grep for the TABLE finds both** — and the table grep is the one this file's
own §12.9(a) already prescribes ("find readers by the MODULE/CONSTANT path,
never by the table literal" — here the inverse, and both directions are needed).

The count is now MEASURED rather than asserted:
`awk '/^#\[cfg\(test\)\]/{exit}' crates/aws-lambdas/src/operator_control_commands.rs |
grep -cE 'rest_fetch_audit|rest_spot_1m|rest_option_chain_1m'` returns the live
reads; after this change it is **0**, every remaining hit being a tombstone.

**Disposition: REMOVED, not re-pointed, and for the reason §12.12 already
gives.** It measures `close_to_data_ms` — *how many seconds after a minute
closed did its data arrive* — which is the exact question the paragraph above
records as having no surviving equivalent. Re-pointing it at
`tv_dhan_feed_last_tick_age_secs` would present ARRIVAL freshness as
minute-close latency, which that same paragraph names as the false-OK this file
exists to stop. Left in place it returns an empty result for `today()` every
day, forever — a latency table that is permanently blank, on the tab an
operator opens to ask whether the box is slow.

Removed with it, as one unit: `REST_LAT_QUERY_MAX_SECS` (the 4-second budget
that existed only for that curl), `parse_rest_lat_row`, the `RESTLAT_ROW=` arm
of `parse_latency`, the `rest_latency` JSON field, and the console's REST-pull
latency table. `LATENCY_TIMEOUT_SECS` is re-derived downward in the same change
— a timeout sized for a query that no longer runs is a number that no longer
means anything.

**⚠ What this leaves unwatched, and it is narrower than it looks:** the
latency tab keeps every BOX-WIDE probe it had — QuestDB round-trip (`QDB=`),
clock skew (`SKEW=`), the dormant order-placement histogram, and the
per-socket live WebSocket delivery lag (`WSLAT_RAW=`, sixteen sockets). What
goes is the per-(feed, leg) REST pull percentile, and nothing replaces it,
consistent with the paragraph above.

**REJECT, in addition to the list above:** re-adding any `rest_fetch_audit`
read in any command array; re-pointing the latency table at a tick-age gauge;
or claiming this file has been audited for retired-table reads without running
the table-literal grep over the production region of every command array.

#### ⚠ TWO RESIDUALS the removal itself left, both found by counting rather than reading

Acting on the correction above produced two defects of its own. Both are fixed
in the same change and are recorded because each would read as deliberate to a
later session, and neither was visible by reading the diff.

**1. A dangling `#[test]`.** The retirement tombstone for
`test_failed_bucket_excludes_never_attempted_minutes` was written UNDER the
attribute rather than over it, so the attribute fell through onto the next
function and `test_errors_render_verbatim_through_esc` carried TWO `#[test]`s.
It compiled, it ran, and every suite stayed green — a duplicate attribute is
not an error. It surfaced only when the ratchet delta (−10) failed to match
the named removals (−11) and the missing one had to be hunted: the annotation
count and the `fn test_*` count disagreed by exactly one.

**The reusable half:** a retirement tombstone replaces an ITEM, and an item
starts at its first attribute, not at its `fn`. Writing the tombstone below a
surviving attribute silently re-parents it.

**2. A dead labeled-line scan.** `parse_feeds_view` built a
`HashMap<String, String>` from every non-marker line on every call. Its only
two inputs were ever `REST_AUDIT=` and `REST_LAT_HOUR=`; with those gone,
`FEEDS_VIEW_COMMANDS` emits marker-delimited JSON and nothing else, so the map
had no input — and after the classification block was retired it had no reader
either. Clippy does not flag it: a `HashMap` that is `insert`ed into is
"used". Removed, with its two rules restated at the site, because re-adding a
labeled line means re-adding the scan and both rules are easy to miss the
second time: it must skip BETWEEN the BEGIN/END markers (a `=` inside a JSON
body is not a field), and any field read that way owes the three-way
ABSENT / UNPARSEABLE / GENUINELY-EMPTY split.

The same pass rewrote the unreachable arm's comment, which still explained the
2026-09-08 incident in terms of a third field the reader can no longer find.
The lesson is kept and re-attached to the two fields that survive.

### ⚠ What is NOT claimed

- **This does not preserve the history's queryability.** The ROWS are retained
  (§12.6 forbids deleting them, and the SEBI allowlists at
  `operator_control_action_commands.rs:88,163` are untouched), and on the
  CURRENT volume the tables exist and can still be queried by hand. What goes
  is the machinery that queried them automatically. On a FRESH volume the
  tables will not exist at all — and that is the honest state, because on a
  fresh volume they would hold nothing either way.
- **`rest_option_contract_1m` is deliberately not in scope.** It has been
  orphaned since 2026-08-21, its console queries are already gone, and adding
  a DDL for it now would be a scope expansion nobody asked for.
- **Retention is unchanged.** All five live names stay in
  `DAY_PARTITIONED_TABLES` with their existing classes (§12.10.7(f)); this
  section touches no retention list, and the `partition_retention_coverage_guard`
  lockstep still binds.

### §12.13 — 2026-09-17: `rest_candle_fold` is RECORDED INERT, mechanically, and NOT removed

§12.10.7(g) left one open item: `[rest_candle_fold]` is `enabled = false` and
its `main.rs` read sites survive, but what it folds is `rest_spot_1m` bars, so
after the removal it is *"a disabled reader of a table nothing writes"* — and
§12.6's REJECT row applies: it *"must be removed or explicitly recorded as
inert in the same change."* This is that disposition.

#### Why NOT removed

The operator's narrowing named two classes and said **"alone"**. The fold is
neither: it is a downstream CONSUMER of one of them. §12.10.6's own REJECT list
bans removing anything else under cover of this quote, and removing the fold
would additionally take the live lane's **exclusivity floor** with it — the
floor that refuses to open a socket while the fold is writing the same
`candles_<tf>` rows. §12.10.3 says in as many words that the other refusal
floors are UNTOUCHED, and §12.10.6 makes weakening any of them a REJECT.

So the module (4,028 lines), its `[rest_candle_fold]` config section, its
runbook, and floor 2 are all left exactly as they are.

#### Why "recorded as inert" had to be mechanical, not prose

Both of the fold's inputs are gone:

| Input | State |
|---|---|
| The live inlet (`send_confirmed_bars`) | **ZERO production callers.** Its only producer was `spot_1m_rest_boot.rs`, calling it at the two flush-ok arms — the persist-CONFIRMED contract that let a bar fold only after its ILP ACK. That file went with the per-minute legs. |
| The boot catch-up | re-folds from `rest_spot_1m`, RETAINED but **FROZEN** — real history, zero rows for any day after 2026-09-16. |

A comment recording that would not have been enough, because the failure it
prevents is silent: flipping the gate to `true` installs the channel, spawns
the task, logs a clean **ARMED** line, and then receives nothing for the whole
session — no error, no counter. That is the producer-less-channel shape
§12.9(e) had to close for `mark_forward`, and it **cannot be closed the same
way**: the inlet is a first-wins `OnceLock` install, so its emptiness is never
observable at runtime. An inert thing that reports itself armed is recorded as
WORKING.

#### What shipped

`rest_candle_fold::LIVE_INLET_HAS_PRODUCER` (`false`), read by `main.rs`
INSIDE the existing config gate. Enabled-but-producerless now emits a coded
`FOLD-01` error with `stage = "no_producer"` naming both dead inputs and the
two ways out, and arms nothing. The disabled path is unchanged; the seal-writer
ordering is unchanged; no floor moves.

**The const is DERIVED, not asserted.** A const is only worth more than a
comment if it cannot go stale, so
`the_inert_const_matches_whether_a_producer_actually_exists` scans every
production file in `crates/app/src` except the fold module and requires the
const to be `true` exactly when one of them calls `send_confirmed_bars`.
Restore a producer and forget the const → fails. Flip the const with no
producer → fails. Bite-proven in both directions, plus a third arm requiring
`main.rs` to actually consult it (a const nothing reads is a comment with a
type).

#### ⚠ NOT claimed

- That the fold works, or could be made to work by a config flip. Re-arming
  needs a producer, a live catch-up source, and the const flipped in the same
  change — and floor 2 still refuses to open a socket while it is enabled, so
  it is a scope decision, not a setting.
- That this reduces any surface. It adds one const, one branch and one test;
  4,028 lines stay. What it buys is that the one way to use them wrongly is now
  loud.

#### What a PR that violates §12.13 looks like (REJECT)

- Flips `LIVE_INLET_HAS_PRODUCER` to `true` without restoring a
  `send_confirmed_bars` producer in the same change (the guard fails; do not
  weaken it to pass).
- Deletes the fold module, its config section, its runbook, or the live lane's
  exclusivity floor citing this section — the narrowing said "alone".
- Replaces the refusal with an `info!`, or drops `stage = "no_producer"`: an
  operator who enabled the fold has to be able to find out why it did not arm.
- Re-arms the fold while `rest_spot_1m` still has no writer, so the boot
  catch-up silently re-folds an empty window.

### What a PR that violates §12.11 looks like (REJECT)

- Creates a CREATE TABLE for a table with no writer so a reader returns empty
  instead of erroring — that is the blank-bar false-OK, restated.
- Removes a reader's QUERY while leaving its alarm, metric filter or EMF name
  in place (the permanently-green dead-monitor class §12.10.5 #5 already bans).
- Deletes a retained table's ROWS, or edits either SEBI allowlist.
- Leaves the operator console's DEFAULT query pointed at a table that may not
  exist on a fresh volume.
- Cites §12.10.5 #6 to justify resurrecting a deleted persistence module: the
  requirement's premise (that the ensure fns survive) is measured false above.

---

## §12.14 — 2026-09-17: the removal's loudest survivor was on the operator's PHONE

**No authorization is claimed.** This records a defect found while closing
§12.11's terraform rows, fixed the same day, and one finding escalated rather
than fixed.

### The defect

Every trading morning the boot Telegram sent, verbatim:

> ✅ Dhan per-minute price capture — armed (fires 9:16 AM to 3:30 PM IST on
> trading days): Dhan spot candles for N indices + Dhan option chain for M
> indices

for legs removed on 2026-09-16. `spot_1m_rest_boot.rs`,
`option_chain_1m_boot.rs`, `dhan_cadence_executor.rs`, `cadence_boot.rs` and
`crates/core/src/cadence/` are all deleted.

**It survived because §12.10.7(e) named the site and the reason, and the reason
was the trap.** That row records *"`main.rs:4201-4206` the boot report's
`spot_1m_enabled` / `chain_1m_enabled` `||` operands"* as a required hand-edit.
The operands read
`spot_1m_rest.enabled || (cadence.enabled && cadence.dhan_lane)` — correct logic,
evaluating flags for modules that no longer compile. `[cadence] enabled` and
`dhan_lane` BOTH still read `true` in `config/base.toml`, so both operands
returned TRUE.

### Why this one outranks every other stale claim in the sweep

Not severity — **placement**. Every other item §12.8–§12.13 corrected sits in a
file somebody has to open: a comment, a docstring, an output description, a
console default. This one is DELIVERED. A green checkmark, on the operator's
phone, once per trading day, asserting a capability that does not exist.

A stale comment costs the next reader a grep. A stale *page* costs the operator
his trust in every page.

### A second false claim in the same block, a month old

Every arm of that message ended `(Groww per-minute legs report separately)`. The
entire Groww feed was removed **2026-08-21**. So the boot Telegram has also been
pointing the operator at a broker's alerts that cannot arrive, since before this
removal began.

### ⚠ And a TEST was pinning both false claims in place

`test_startup_complete_per_minute_capture_wording_arms` asserted the rendered
message **must contain** `"Groww per-minute legs report separately"`. For a
month it would have FAILED any attempt to remove that sentence.

That is the durable half of this section. This file has recorded vacuous guards
(a scan that cannot fail) and stale guards (a claim that went untrue). This is a
third shape and the worst of them: **a test that asserts a message says
something false does not merely miss the bug — it defends it, and it turns
fixing the bug into a test failure.** When a wording assertion and reality
disagree, check which one moved before assuming the test is right.

The replacements assert the two properties that are checkable and that matter —
never claims armed, never names the removed feed — rather than freezing one
exact sentence.

### The fix shape, and why config was not re-gated

Constant-folded to `DHAN_PER_MINUTE_LEGS_EXIST`, not re-gated on a flag. **A
flag cannot arm a module that is not compiled**, so reading config here can only
ever produce a wrong answer, and flipping `[cadence] enabled` back would
silently restore the page. Same shape and same reason as
`rest_candle_fold::LIVE_INLET_HAS_PRODUCER` (§12.13).

`boot_report_capture_claim_guard.rs` does not stamp a `false` — it DERIVES the
expected value from whether a producing module exists on disk, so the const
cannot go stale in either direction.

The event's shape is read by 43 sites, so it is unchanged: the three "armed"
arms are kept and annotated unreachable rather than collapsed. They still carry
the dead Groww clause; that is deliberate and recorded at the site, because they
cannot render and the guard refuses to let them become reachable.

### ⚠ NOT fixed — escalated instead

`crates/app/tests/depth20_apply_properties.rs::re_planning_after_the_real_apply_is_quiet`
is **intermittently red on `main`**, and will break a merge at random. Found
while running the app suite for this change; it is pre-existing and unrelated to
the removal.

Its `layout()` generator has **no distinctness constraint** while its `wire()`
sibling does — and `wire()`'s carries a written justification (*"the dial
deduplicates before subscribing, so a connection cannot hold a repeat"*). So
`want` can ask for one contract on TWO sockets at once; the apply satisfies it on
one, the other still wants it, and re-planning re-asks. That is exactly the
`second > first` the property forbids.

Deliberately not fixed here: the within-socket case is confidently unreachable by
`dedup_subscribe_set`, but the **cross-socket** case — the one the failing seed
hits — needs a reachability claim about `depth20_name_board.rs`, which is outside
the operator's "alone" narrowing. Constraining a generator without proving the
input unreachable would hide a real convergence bug, and convergence is
load-bearing: it is what stops the planner burning a connection's whole swap
budget on churn while its counters read healthy.


#### ✅ RESOLVED 2026-09-18 — and the MECHANISM recorded above is WRONG

The paragraphs above say the residual needs "a reachability claim about
`depth20_name_board.rs`". That claim was made, and it holds exactly:

| Builder | one running `seen` set | flat list then `chunks()` |
|---|---|---|
| `depth20_layout.rs::build_depth20_layout` | `:207`, claimed at `:233` / `:321` / `:327` (pair-atomic, `:331` undoes a half-claim) | `:341` |
| `depth20_name_board.rs::build_name_layout` | `:1061`, claimed via `claim_instrument` `:458-469` | `:1197` |

Those two are the ONLY producers of a `want` — the production call sites are
`depth_rebalance.rs:1891` (name board) and `:1983` (layout fallback), and
`layout.sockets.push` has **zero** occurrences outside those files, so nothing
mutates a layout after it is built. `claim_instrument` short-circuits its
`seen.insert` when the socket buffer is full, so a DROPPED instrument never
falsely claims a key. A globally-distinct `want` is therefore what production
emits, and constraining the generator to match it hides nothing.

**⚠ The MECHANISM this section records is not the one that fires.** The text
above says the apply "satisfies it on one, the other still wants it, and
re-planning re-asks" — deferred work re-asked. That shape was tested directly
and **converges** (1 swap, then 1). What actually fires is a **PAIRING FLIP**:
`match_sockets_by_overlap` pairs a wire socket to a layout socket by key
overlap, so acquiring a duplicated key CHANGES a socket's overlap profile and
the next minute pairs it against a DIFFERENT layout socket — and the
re-pairing costs MORE swaps than the first plan. `second > first` comes from
the re-pairing, never from a deferral.

**Measured, not argued** (temporary instrumentation, tree restored clean):

| Check | Result |
|---|---|
| Convergence, globally-distinct generator | **100,000 cases PASS** |
| Multi-minute fixpoint (0 swaps), 20,000 cases | **0 failures; settles in ≤2 minutes** |
| Same fixpoint with a DUPLICATED `want` | **3.675% never settle** — the excluded shape is genuinely non-convergent |
| Per-socket-only dedup (the `wire()` shape), 50,000 cases | **FAILS** — cross-socket repeat is the sole trigger, so the global constraint is minimal rather than a sledgehammer |

**Honest cost of the constraint:** average non-empty sockets 1.72 → 1.62,
average instruments per case 6.08 → 4.36, and 60.1% of cases still produce a
non-quiet plan. The narrowing is real and is bounded; the removed slice is the
shape production cannot emit.

**Also corrected, because it was load-bearing in the reasoning:** `wire()`'s
justification cites `dedup_subscribe_set` (`dhan_feed_stack.rs:720`), which is
reached only from `build_feed_stack_plan` — the BOOT dial. The per-MINUTE
guarantee actually comes from the arrivals filter `!have.contains(..)`
(`depth20_track.rs:342`). The property is sound; the stated reason was half of
it.

**⚠ NOT claimed:** that the three retained `cc` regression seeds still bite.
They replay a recorded RNG *seed* against a CHANGED generator, so all three now
pass — they are inert, and the live proof is the new bite-proven unit test
(neuter `depth20_track.rs:368`'s `arrivals.retain` and it fails), not the seed
file. The seed file is retained unedited so that "the seeds were not touched"
stays checkable.
**What a PR that violates §12.14 looks like (REJECT):** re-gates the boot
report's capture fields on config; deletes `DHAN_PER_MINUTE_LEGS_EXIST` instead
of flipping it; makes one of the three unreachable arms reachable without
correcting its Groww clause; re-adds a test assertion requiring an
operator-facing message to state something false; or silences the depth-20
proptest by deleting its seed, loosening its assertion, or marking it `#[ignore]`.

---

## §12.15 — 2026-09-24: the 1-MINUTE ACCURACY CHECK IS RESTORED, and S3 archival waits for it

> **Authority:** this section PARTIALLY REVERSES §12.10 for the VERIFICATION class
> only. The per-minute price pulls stay removed. The socket boot floor stays
> removed (§12.10.3 stands). Recorded BEFORE any code, per the rule-file-first law.

### §12.15.0 The verbatim operator demands (preserve EXACTLY, typos included)

**Quote 1 (2026-09-24):**
> "See one and only when our cross verification of one min us fully finished alone right then our s3 archival should happened entilrey right dude"

**Quote 2 (2026-09-24, the authorization):**
> "Bro use the 1 min cross verification alone as whatever I have discussed it to you as the requirement provide it dude okay? Note only one min cross verification dude don't need to rebuild internal timeframes for this cross verification dude then go ahead with this S3 also dude okay? Fix and resoleve everything dude and then merge and deploy it dude okay? Always achieve O(1) everywhere."

Quote 2 rejects the alternative this session offered (gating S3 on the internal
`tf_consistency` rebuild). The gate is the EXTERNAL comparison: our `candles_1m`
(`feed='dhan'`) against Dhan's own 1-minute `charts/intraday` tape.

### §12.15.1 What comes back, and what does not

| Surface | Disposition |
|---|---|
| `POST /v2/charts/intraday`, interval `"1"`, ONCE per trading day after 15:41 IST, for the main-feed spot/index targets | **RESTORED — verification only.** Never written to `ticks` / `candles_*`. The raw vendor answer goes to `dhan_rest_1m_tape` only |
| `dhan_live_crossverify_cell_audit`, `dhan_live_crossverify_daily`, `dhan_rest_1m_tape` writers | **RESTORED** (the tables were retained; only the writers were deleted) |
| The comparator (`dhan_live_crossverify.rs`) | **RESTORED** from `53ea4b6b6^`, adapted: a local sequential pacer replaces the deleted shared Data-API limiter |
| The three `ws-gap-03-xverify-{vacuous,failed,diverged}` log-filter alarms | **RESTORED** (dated row in `dhan-rest-only-noise-lock-2026-07-14.md` §2.5) |
| Per-minute spot-1m pull, per-minute option-chain pull, expirylist | **STAY REMOVED** |
| The boot floor that refused to open sockets without the verifier | **STAYS REMOVED.** The verifier is its own task; the live lane never waits for it |
| An internal timeframe rebuild as the gate | **NOT used** (Quote 2) |

### §12.15.2 The S3 gate (LOCKED)

| Aspect | Locked value |
|---|---|
| What is held | the DAILY post-market archive leg's partitions of trading day D |
| Held until | a `dhan_live_crossverify` day marker exists for D. A marker is written only on a MEASURED verdict (clean or diverged). A vacuous or failed run writes no marker *(⚠ CORRECTED 2026-12-24: `partial` is measured too and writes the marker, as §12.15.9 records; what a run must also cover is in §12.15.14 and §12.15.18)* |
| Non-trading day | treated as verified — there is nothing to compare |
| Hold ceiling | `MAX_CROSSVERIFY_HOLD_DAYS`. Past it the partition archives anyway, with a loud coded error — the disk must never fill waiting on a check that cannot finish |
| Disk-pressure leg | **NOT gated.** Losing the box to a full disk costs more than archiving an unverified day. It logs that it archived unverified data |
| Held partitions | counted (`held_unverified`), never counted as failures, and never block the daily verdict |

### §12.15.3 Honest envelope

> "The check compares every in-scope minute of the spot/index targets at
> integer-paise precision, once per trading day, and holds that day's S3
> archive until it has run. **NOT claimed:** coverage of F&O contracts — their
> Dhan `instrument` string is not derivable from the segment, so they are
> counted as unverifiable and skipped, as before. **NOT claimed:** that the
> vendor tape is ground truth — it is an independent record, and a divergence
> means the two disagree, not which one is wrong. **NOT claimed:** that the
> hold never expires — past the ceiling the day archives unverified, loudly."

### §12.15.4 What a PR that violates §12.15 looks like (REJECT)

- Re-adds any per-minute REST pull under cover of this section.
- Makes the live lane wait for, or refuse to start without, the verifier.
- Writes a marker on a vacuous or failed run.
- Gates the disk-pressure archive leg.
- Holds a partition past `MAX_CROSSVERIFY_HOLD_DAYS` without a loud coded error.
- Writes the vendor tape into `ticks` or `candles_*`.

### §12.15.5 — 2026-09-24: a failed check RETRIES THE SAME DAY instead of waiting until tomorrow

**The verbatim operator demand (2026-09-24, typed directly in-session — preserve EXACTLY, typos included):**

> "fix the same-day retry gap and merge deploy it dude.Always achieve O(1) everywhere."

Recorded before the code, per the rule-file-first law. It changes WHEN the §12.15 check runs, not WHAT it compares.

**The gap.** When the 15:41 IST run failed (no token, a run error, zero minutes compared, rows not persisted, or an incomplete run), the loop slept until the next day. The day never got its marker, so §12.15.2 held that day's S3 archive for the full `MAX_CROSSVERIFY_HOLD_DAYS` and then archived it unverified.

| Aspect | Locked value |
|---|---|
| Attempts per trading day | at most `XVERIFY_MAX_ATTEMPTS_PER_DAY` = **4**, the first included |
| Gap between attempts | `XVERIFY_RETRY_INTERVAL_SECS` = **900 s** *(superseded 2026-10-06, §12.15.8: **760 s**)* |
| Longest attempt | token wait (300 s) + `run_budget_secs` (600 s default) + 60 s persist margin = **960 s** |
| Last start | an attempt is started only if it can finish by the **17:30 IST** evening stop *(superseded 2026-10-06, §12.15.8: it must finish by **17:23 IST**, before the 17:25 scheduled-stop window; the 17:30 bound was a defect)* |
| Worst case with the default budget | all 4 attempts fit before 17:30 exactly (pinned by test) *(superseded 2026-10-06, §12.15.8: still 4 attempts, ending exactly at 17:23)* |
| Page | ONCE per day, after the last attempt: `xverify_vacuous` or `xverify_failed`. Each attempt only logs a `warn!` with a source no filter matches *(amended 2026-10-06, §12.15.8: a day whose only attempt in this process was skipped for time pages `xverify_failed` at the skip, BEFORE the 17:50 evening attempt; pages are once per IST day across processes through the paged marker)* |
| Divergence page | fires on the first attempt that measures it; a retry never pages it again |
| Marker rule | unchanged — `should_write_marker && run_is_complete`, now expressed by `classify_attempt` and proven equal across every outcome |
| Counter | `tv_dhan_xverify_retries_total{reason}` — local `/metrics` only, no EMF name, no alarm |

**What does NOT change:** the alarms and their filters, the S3 hold and its ceiling, the disk-pressure leg, the live lane (it never waits for this check), and every §12.15.4 REJECT row.

**⚠ Honest limit.** A boot catch-up that starts after about 17:14 IST gets no retry, because its next attempt could not finish before 17:30. That day falls back to the §12.15.2 hold ceiling, as before.

**What a PR that violates §12.15.5 looks like (REJECT):** pages `xverify_failed` or `xverify_vacuous` on every attempt; starts an attempt that could still be running at 17:30 *(amended 2026-10-06, §12.15.8: at 17:23)*; raises the attempt count or shortens the interval without re-checking the evening-stop fit; writes the marker on any condition other than `classify_attempt` returning `Ok` in the same attempt, or in the immediately previous same-process attempt when that attempt failed only with `MarkerNotWritten` *(amended 2026-10-06, §12.15.7: the marker-only retry)*.

### §12.15.6 — 2026-09-25: the depth-held OPTION contracts are checked too, in a separate pass

**The verbatim operator authorization (2026-09-25, typed directly in-session):**

> "go ahead with all of these dude okay?"

Given in DIRECT response to a list whose second item was: *"An after-close check of the day's depth-held OPTION contracts against Dhan's own 1-minute record. A dated rule amendment must land first."* That is the §28.2/§28.3 authorization shape: a general go-ahead answering an ENUMERATED list selects the enumerated work. Recorded HERE before the code, per the rule-file-first law.

**The gap.** §12.15 compares spot and index targets only. F&O contracts were skipped because `dhan_intraday_instrument_for` cannot derive a Dhan `instrument` string from the segment alone (§12.15.3). So the contracts the depth sockets watched all day — the ones the operator cares most about — were never checked against any external record.

**Why it is derivable now.** A depth-held contract is always an option (depth-20 and depth-200 carry stock and index options, never futures — 2026-09-18 THIRD). The contract map already classifies every option as `OptionFamily::Index` or `OptionFamily::Stock` from the daily master, which is exactly `OPTIDX` or `OPTSTK`. No guessing.

| Aspect | Locked value |
|---|---|
| Scope | contracts held by EITHER depth pool at any publish during the IST day, segment `NSE_FNO` only |
| Instrument string | `OPTIDX` for `OptionFamily::Index`, `OPTSTK` for `OptionFamily::Stock`, from the contract map. A contract the map cannot resolve is COUNTED and skipped, never guessed |
| Cap | `XVERIFY_MAX_OPTION_TARGETS` = **300**, taken in `security_id` order; the rest are counted as truncated |
| When | ONCE per trading day, after the spot check's outcome is final (success or last attempt), same task |
| Budget | its own `run_budget_secs` (`XVERIFY_OPTION_PASS_BUDGET_SECS` = **150**); the pass starts only if it can finish by **17:30 IST** |
| Pacing | the existing 334 ms REST pacer — ≤ 3 requests/s, ~100 s for 300 contracts |
| Persisted | cell and tape rows only, into the same audit tables. **NO daily row** — the daily DEDUP key `(ts, trading_date_ist, feed, outcome)` would collide with the spot row |
| Marker / S3 hold | **UNAFFECTED.** The option pass never writes, blocks or delays the §12.15.2 day marker, and never changes the retry verdict |
| Page | **NONE.** A catastrophic divergence logs one `warn!` with `source = "xverify_options_diverged"`; no filter matches it |
| Counter | `tv_dhan_xverify_option_pass_total{outcome}` — local `/metrics` only, no EMF name, no alarm |
| `oi` | stays `false` in the request body, as for the spot check |

**⚠ Honest limits (Rule 11).**
- The held-today set lives in RAM. A restart forgets contracts held only before it; those are not checked that day.
- It checks the MAIN-FEED CANDLES of the depth-held contracts, not the depth books. Dhan publishes no historical depth record to compare against.
- A thin option can have legitimate `missing_live` / `missing_rest` minutes; they are reported, not treated as divergence.
- No live run has happened yet. The first session with this build is the measurement.
- **⚠ ADDED 2026-12-24: this pass has had nothing to check since 2026-10-21.** Its scope is the contracts the depth sockets held, and the depth sockets are switched off (`websocket-connection-scope-lock.md`, 2026-10-21), so no option contract's 1-minute candles are compared with Dhan's record on any day. Until now the log said only that there were no contracts "today"; it now says the check is off. Feeding the pass from main-feed contracts instead changes the Scope row above and needs a dated owner quote here first.

**What a PR that violates §12.15.6 looks like (REJECT):** lets the option pass affect the day marker or the retry verdict; appends a daily row from the option pass; guesses an instrument string for an unresolved contract; checks futures or `BSE_FNO` under cover of this section; raises the cap or the budget without re-checking the 17:30 fit; adds an alarm or EMF name for the option pass without its own dated row and a lever.

### §12.15.6-i — 2026-09-25 (same day): the held-today set survives a restart, and a cut-short pass is labelled `partial`

**No new authorization is claimed.** This closes the first honest limit of
§12.15.6 ("A restart forgets contracts held only before it") and sharpens the
pass counter. It does not change what the pass compares, its cap, its budget,
or its independence from the day marker.

| Change | Mechanism |
|---|---|
| The held-today set is saved | `data/instrument-cache/depth-held-today.json`, holding the IST day and the keys. Written only when the set GROWS, via tmp + rename, with no fsync. The write happens outside the lock, on the steering task, never on the frame drain. |
| It is reloaded at startup | When depth steering starts, the file is read. Its keys are loaded only if its IST day is today. A missing, unreadable or earlier-day file loads nothing, and the pass runs on what this process sees. |
| A failed write is loud once | The first failure of the IST day logs `warn!(code = WS-GAP-02, source = "held_today_persist_failed")`. No page. See the noise lock §2.3w addendum. |
| `partial` outcome | A pass that compared something but stopped at its budget, or had one or more vendor fetches fail, is counted `partial`, never `measured`. |
| All 8 labels seeded | `skipped_late`, `no_targets`, `no_token`, `vacuous`, `measured`, `partial`, `diverged`, `failed` are each seeded with `increment(0)` at the start of every pass, so a first occurrence is never lost to the agent's first-sample rule. Local `/metrics` only: no EMF name, no alarm. |

**⚠ Honest limits (Rule 11).**
- With no fsync, a HOST crash (not a process restart) can lose the last write.
  The next growth rewrites the whole set, so the loss is bounded to the
  contracts added since the previous write.
- The file is capped by the same `MAX_DEPTH_HELD_TODAY` as the set, so it
  cannot grow without bound.
- Still no live run. The first session with this build is the measurement.

**What a PR that violates §12.15.6-i looks like (REJECT):** writes the file on
every publish instead of on growth; writes it while holding the set's lock or
from the frame drain; reloads keys from an earlier IST day; counts a cut-short
pass as `measured`; or adds an alarm or EMF name for the pass counter without
its own dated row and a lever.

### §12.15.7 — 2026-10-06: the day marker means what it says

**The verbatim owner approvals (2026-10-06, typed directly in-session — preserve EXACTLY, typos included):**

> "Go ahead with whatever you want dude"

> "See do everything whatever is recommended dude okay?"

Given in direct response to the recommended cross-verification hardening list
(plan ITEM 51, `.claude/plans/active-plan-feed-hardening.md`). This section is
sub-item **51a** and is recorded HERE before the code, per the rule-file-first
law. It changes what "recorded" means for the §12.15.2 marker. It does not
change what the check compares, when it runs, its attempt count, its spacing,
its alarms, or the hold ceiling.

**The gap (Verified by reading the code at `60bdfd97a`).**
- The marker write returned nothing. A failed write logged one uncoded `warn!`,
  and the attempt still logged "recorded" and returned success, so there was
  no retry and no page while the S3 hold stayed on.
- The write was an in-place `std::fs::write`, and the reader checked only that
  a file existed, so a torn or zero-length marker read as a verified day.
- A mid-run audit flush that failed discarded its rows, yet the run still
  counted as persisted when the final flush and the daily row landed. The
  marker then released the S3 hold with incomplete cell and tape tables.
- Every marker write swept same-task markers older than 7 days, while the
  archive gate reads markers for partitions up to the largest hot window
  (90 days) plus the 3-day hold. A verified day then read as unverified and
  logged a false "archived WITHOUT a cross-verification" line.

| Aspect | Locked value |
|---|---|
| "Persisted" | every finding, tape row and daily row was ACKed by the database, with **zero** rows discarded and **zero** rows refused at append. One lost row makes the attempt fail with `reason = audit_rows_lost` |
| Marker write | temp file `<task>-<date>.marker.tmp`, `fsync`, `rename` to the final name, then `fsync` of the folder (and of its parent if the folder was just created). A failure before the rename is an error; a failure of the folder sync after the rename is a coded `warn!` and counts as written |
| Marker read | the file must contain the exact line `delivered_date_ist=<date>`, read through a 4 KiB cap. Empty, torn, wrong-date and unreadable files read as absent (fail-open: the check re-runs) |
| Marker write failure | a failed attempt with `reason = marker_not_written`. The next attempt is **marker-only**: it writes the marker and nothing else (no token wait, no vendor fetch, no persist, no divergence page). Attempt count, 900 s spacing and the 17:30 fit are unchanged |
| Page | only after the last attempt, on the existing `xverify_failed` source, whose meaning is unchanged: the check did not record today after every attempt *(amended 2026-10-06, §12.15.8: a skipped day pages at the skip, before the evening attempt; once per IST day across processes)* |
| Marker keep | cross-verification markers are kept **400 days** (`CROSSVERIFY_MARKER_KEEP_DAYS`), compile-time asserted above 90 + `MAX_CROSSVERIFY_HOLD_DAYS`. Other daily markers keep 7 days. A boot `warn!` (`source = "xverify_marker_keep_short"`) fires once if a configured gated hot window plus the hold comes within 3 days of the keep |
| Rows counter | For the spot check, `tv_dhan_feed_xverify_rows_total` counts rows the database ACKed, never rows that were discarded. The §12.15.6 option pass still adds every row of a pass whose final flush landed, a discarded chunk included (its discards count on `tv_dhan_live_xverify_audit_rows_discarded_total`); 51b–51j may narrow that |
| Option pass (§12.15.6) | unchanged: it keeps its discard-then-continue shape on purpose, because it writes no marker and never pages |

**⚠ Honest limits (Rule 11).**
- A database ACK means accepted into QuestDB's WAL, not applied. A WAL-suspended table still ACKs.
- Only the marker folder and at most its parent are fsynced. A newly created grandparent (`data/state`) is not, so after a host crash the marker can be lost. A lost marker is the safe direction: the day re-runs or stays held.
- Markers the 7-day sweep already deleted before this change cannot be recovered. Those days still take the hold-ceiling override and log the false line once their partitions age past the hot window.
- MarketData-class tables keep a 15-day hot window, longer than the 3-day hold, so for them the gate can only Proceed or Override, never Hold. The hold bites on Depth and Intraday only. The 400-day keep fixes the false override, not this.
- The fixed temp name assumes one writer per task, which the single-instance lock provides.
- A refusal that repeats on every attempt (a schema conflict) leaves the day unmarked; it archives after the hold ceiling, loudly.

**What a PR that violates §12.15.7 looks like (REJECT):** a marker write that returns unit or whose result can be dropped; a marker reader that only checks `is_file()`; a cross-verification sweep horizon shorter than the gated hold lookback; counting a discarded or refused audit row as persisted; a marker-only retry that re-runs the check, re-fetches the tape or re-pages the divergence; a new alarm, filter or page source for these failures without its own dated row in the noise lock.

### §12.15.8 — 2026-10-06: every attempt ends by 17:23, under a timeout, and the last attempt is decided once

**The verbatim owner approvals (2026-10-06, typed directly in-session — preserve EXACTLY, typos included):**

> "Go ahead with whatever you want dude"

> "See do everything whatever is recommended dude okay?"

Given in direct response to the recommended cross-verification hardening list
(plan ITEM 51, `.claude/plans/active-plan-feed-hardening.md`). This section is
sub-item **51b** and is recorded HERE before the code, per the rule-file-first
law. It changes WHEN an attempt may run and how long it may take. It does not
change what the check compares, the marker rule (§12.15.7), the alarms, their
filters, or the hold ceiling.

**The gap (Verified by reading the code at `750a45701`).**
- §12.15.5 bounded every attempt by the 17:30 IST evening stop
  (`EVENING_STOP_SECS_OF_DAY_IST`). The box's scheduled-stop window starts at
  **17:25** (`shutdown_class::SCHEDULED_STOP_WINDOW_START_SECS_OF_DAY_IST` =
  62,700), because the stop cron's jitter is absorbed from there. An attempt
  allowed to end at 17:30 could be killed by the stop half-way. **The old
  17:30 bound was a defect, not a margin.**
- Nothing enforced the bound. `attempt_max_secs` was a calculation; an attempt
  that ran long (a slow token, a slow QuestDB read, a vendor fetch past the
  budget) simply kept going.
- Whether an attempt was the last was decided AFTER it, from its actual end
  time. Plan item 51d needs to know BEFORE the read whether a not-ready read
  may be retried, so the decision must be made once, before the attempt, and
  never revised.

| Aspect | Locked value |
|---|---|
| End bound | `XVERIFY_LAST_END_SECS_OF_DAY_IST` = **17:23 IST** (62,580) = `XVERIFY_DEADLINE_SECS_OF_DAY_IST` (17:24, 62,640) − 60 s, where the deadline = the scheduled-stop window start (17:25) − 60 s. Both derived from the `shutdown_class` constant, never literals; compile-time asserted `RUN (15:41) < LAST_END < DEADLINE < 17:25 ≤ 17:30` |
| Gap between attempts | `XVERIFY_RETRY_INTERVAL_SECS` = **760 s** (supersedes §12.15.5's 900 s) |
| Worst case with the default budget | 4 attempts of 960 s each, 760 s apart, end **exactly** at 17:23: 56,460 + 960 + 3 × 1,720 = 62,580 (compile-time asserted and pinned by test; supersedes §12.15.5's "fit before 17:30") |
| Last start | an attempt is started only if its full length (token wait 300 s + run budget + 60 s persist margin) ends by 17:23 (supersedes §12.15.5's "finish by 17:30") |
| Shrunk budget | `attempt_budget_secs(now, config)`: the configured budget, or, when that would end after 17:23, the room left (`17:23 − now − 300 − 60`). A room below **120 s** (`XVERIFY_MIN_ATTEMPT_BUDGET_SECS`) skips the attempt: coded `warn!`, `source = "xverify_attempt_skipped_no_time"`. When no attempt ran before it in this process the day does not end there: see Evening attempt and Page. After a real failure in this process the day ends with that failure. A run cut short by a shrunk budget ends `budget_elapsed`, which is `incomplete`, so it never writes the marker |
| Timeout | every full attempt runs under `tokio::time::timeout(attempt_max_secs(budget))`. On elapse: coded `warn!`, `source = "xverify_attempt_timed_out"`, the attempt fails `incomplete`. The option pass runs under `timeout(attempt_max_secs(150))`; on elapse `source = "xverify_options_timed_out"`, outcome label `timed_out` |
| Persist bound | the timeout can stop an attempt only at an `.await`, and the audit persist runs synchronously after the last one, so the persist bounds itself to the SAME instant (the attempt's `deadline` = its start + `attempt_max_secs(budget)`, the instant the timeout fires). For each row it reads the clock once and checks, before the append and again after it (on the buffer a batch flush would send; 51b review: checking only before the append let a flush start one row larger than the one checked), that a flush of the buffer, started at that reading, ends by the deadline in the ILP client's worst case: `request_timeout` 5 s + buffer bytes at `request_min_throughput` 102,400 B/s (questdb-rs 6.1.0's own formula; both pinned in the writer's conf, `DhanLiveXverifyAuditWriter::flush_worst_case`). If not, it stops: the buffered rows are abandoned (`DhanLiveXverifyAuditWriter::abandon_pending`, counted on the local-only `tv_dhan_live_xverify_audit_rows_abandoned_total`), the rows never appended are counted in the log line, the stop itself is counted on the local-only `tv_dhan_xverify_persist_deadline_stops_total{pass="spot"}`, coded `warn!` `source = "xverify_persist_stopped_at_deadline"`, the attempt fails `not_persisted`, no marker; when that attempt was the day's last, the `xverify_failed` page follows. A deliberate stop of a recomputable write is NOT a lost audit row: it never adds to the §2.10 `audit_rows` members `tv_dhan_feed_xverify_persist_errors_total` or `tv_dhan_live_xverify_audit_rows_discarded_total` (either would page `tv-<env>-audit-rows-lost` per attempt, against §12.15.5 and §12.15.6); a flush that FAILS still does, as before. The marker is not written past the deadline (`xverify_attempt_timed_out`, `stage = "marker"`). The option pass's persist does the same against its own timeout instant (`xverify_options_persist_stopped_at_deadline`, `pass="options"`); an empty buffer owes no flush and is never a deadline stop. The marker decision is the pure `marker_step`, unit-tested at, before and after the deadline |
| Last attempt | decided ONCE, before the attempt: `is_last = retry_delay_secs(n, start + attempt_max, attempt_max).is_none()` (`attempt_is_last`), from the configured budget. After the attempt the same value is used: last → the one page; otherwise sleep 760 s and try again. A marker-only attempt (§12.15.7) uses the same rule |
| Option pass (§12.15.6) | starts only if it ends by 17:23 (`option_pass_fits`), as before but on the new bound, and only on the same IST day as its spot check (51b review: an evening attempt that ran past midnight would otherwise start it against the next day's empty held set; counted `skipped_late`) |
| After the stop window | an attempt that starts at or after **17:50** (`XVERIFY_EVENING_START_SECS_OF_DAY_IST`, next row; a manual evening boot) runs once with the configured budget, under the timeout, as before this change. Starts from about 17:15 up to 17:50 are skipped, then retried at 17:50 (next row). *(⚠ CORRECTED the same day, second 51b review: this bound was 17:45, `SCHEDULED_STOP_WINDOW_END_SECS_OF_DAY_IST`, which is also the instant the start-watchdog `stop_check` fires, so an attempt started then could be stopped mid-run.)* |
| Evening attempt | when the day's only attempt in this process is skipped for time (a start between about 17:15 and 17:50), the day does not end there. The loop gives the day's notice at once (Page row), sleeps until **17:50** (`XVERIFY_EVENING_START_SECS_OF_DAY_IST` = `START_WATCHDOG_STOP_CHECK_SECS_OF_DAY_IST` 17:45 + `XVERIFY_STOP_CHECK_MARGIN_SECS` 300 s; the 17:45 constant is pinned by test to the `start_watchdog_stop_check` cron, `cron(15 12 ? * MON-FRI *)`, and the evening start to the hourly `curfew_check` cron), checks it is still the same IST day, and makes ONE full attempt with the configured budget under the timeout; that attempt is attempt 1 and the last. Two scheduled stops act on a weekday box before 17:50, both in `start_watchdog`: the **17:45 `stop_check`** stops any box launched before the 17:30 trigger and does NOT read the keep-alive override, and the **hourly `curfew_check`** (17:35) stops a box outside 08:00–17:30 that has no keep-alive and is past its 45-minute launch grace. So on a weekday a box launched before 17:30 is stopped during the wait, whether its 17:30 stop failed or the operator set keep-alive; the attempt never starts, and the day was already reported at the skip. The attempt runs on a box nothing has stopped by 17:50: one started by hand after 17:30 (the `stop_check` leaves it alone and the curfew's grace runs 45 minutes from launch), or a weekend special session kept up by keep-alive. The loop waits at most once; if the 17:50 attempt still cannot start, the day ends `skipped_no_time`. The wait sleeps on the monotonic clock and the attempt is gated on the wall clock, so a wall clock stepped back during the wait (an NTP step) wakes short of 17:50: the loop sleeps the shortfall, at most `XVERIFY_EVENING_RESLEEP_MAX` (3) times, before the gate (51b review). An unshrunk budget is capped at one day for the timeout instant, so a huge configured `run_budget_secs` cannot overflow it (51b review: `Instant + Duration` panics, and `panic = "abort"` would stop the process). *(⚠ CORRECTED the same day, second 51b review: this row slept to 17:45 and said a process alive then "means the scheduled stop did not happen (a weekend special session with no stop cron, a failed EC2 stop, an operator keeping the box up), so nothing is stopped by it". The 17:45 `stop_check` and the 17:35 curfew contradict both weekday cases (Verified by reading `deploy/aws/terraform/start-watchdog-lambda.tf` and `crates/aws-lambdas/src/start_watchdog.rs`).)* |
| Page | once per IST day ACROSS processes, on `xverify_failed` / `xverify_vacuous`. Every page of a final failure writes a same-day paged marker (task `dhan_live_crossverify_paged`, `data/state/daily/`, the default 7-day keep); while it exists, a later final failure the same day is a coded `warn!`, `source = "xverify_already_paged_today"`, not a second page. A day whose only attempt in this process was skipped for time is reported at the skip, BEFORE the evening wait (the scheduled stop may end the process first): it pages `xverify_failed` with `reason = "skipped_no_time"` unless the paged marker exists for today, and then it is a coded `warn!`, `source = "xverify_day_not_attempted"`, naming the marker. So a day nobody was told about is always paged (before 51b review it was only logged, on the unchecked belief that an earlier process had paged), and a day already paged is not paged twice. A marker that cannot be written is a coded `warn!`, `source = "xverify_paged_marker_write_failed"`; the page stands and a later failure the same day pages again (loud, never silent). This includes `xverify_vacuous`: after any same-day page, a final failure that compared zero minutes is the `xverify_already_paged_today` warn with `reason = "vacuous"`, log only (51b review: stated, not changed; the page that already went out says today is unverified and S3 is held, and "fewer pages, never more per day" is the noise-lock contract; the vacuous detail is in that log line). No new alarm, metric filter or EMF name: the page is the existing `xverify_failed` filter (noise lock §2.5, its 51b-review note); every other new source is log-sink-only |

**⚠ Honest limits (Rule 11).**
- `tokio::time::timeout` can stop an attempt only at an `.await`. The audit
  persist runs synchronously after the comparison returns, so it bounds itself
  (the Persist bound row): it never STARTS a flush whose worst case ends after
  the deadline. That the client really gives up at `request_timeout` +
  bytes / `request_min_throughput` is **Verified** by reading questdb-rs 6.1.0
  (`sender/mod.rs`, `retry_timeout=0`, so no retry on top); that the HTTP
  agent's timeout covers connect and the whole response is **Assumed**. The
  appends between checks are CPU only (microseconds a row). The marker write
  is one small file, `sync_all` and rename; on a stalled disk it is not
  bounded (**Risk**, the same file write the marker has always done).
- The persist bound is honest in the SAFE direction: on a slow but healthy
  QuestDB near the deadline it stops early (a flush of 20,000 rows at about
  272 B a row has a worst case near 58 s), so the attempt fails
  `not_persisted` and no marker is written, where an unbounded persist might
  have finished. That trades a possibly verified day for never running into
  the stop window.
- A run that hits its budget can still be inside one vendor fetch (up to
  `fetch_timeout_secs`, 10 s by default) or a live read. The timeout cuts it
  there; a run cut by the timeout persists nothing for that attempt.
- Deciding the last attempt from the latest possible end is conservative: with
  the default budget, a first attempt that starts after 16:38:20 gets no retry,
  even if it fails in a second. §12.15.5's "after about 17:14" no longer holds.
- Scheduled stops after 17:30 on a weekday: the start-watchdog `stop_check` at
  17:45 (box launched before 17:30, keep-alive ignored) and the `curfew_check`
  at :35 IST every hour (`cron(5 * * * ? *)` is UTC; no keep-alive, past the
  45-minute launch grace)
  (**Verified** by reading the terraform and the Lambda). The 17:50 start
  leaves 300 s for the `stop_check`'s stop to land; that EventBridge delivery,
  the Lambda's StopInstances call and the guest shutdown fit in 300 s is
  **Assumed**. A weekday box that BOTH stops failed to stop (each failure pages
  through the watchdog) and has no keep-alive meets the curfew again at 18:35,
  after the 17:50 attempt's default worst-case end (960 s, 18:06), so the
  curfew cannot cut that attempt; only a configured budget long enough to run
  past 18:35 could be cut, and the cut is the safe direction, no marker.
  *(⚠ CORRECTED the same day, third 51b review: this read ":05 every hour" and
  "18:05, which can cut the 17:50 attempt", an IST time stated from the UTC
  cron minute.)* *(⚠ CORRECTED the same day, second 51b
  review: this line read "That no scheduled stop comes after 17:45 is
  **Assumed** from the stop cron (weekday-only, 17:30) and the window
  `shutdown_class` uses for its jitter", which the `stop_check` and the curfew
  contradict.)*
- On a weekday a restart between about 17:15 and 17:30 on a box launched
  before 17:30 is therefore NOT re-checked the same day: the box is stopped
  during the evening wait. The day is reported at the skip and the S3 hold
  ceiling applies (**Limitation**, by design: the evening attempt must not
  race a stop it cannot see).
- On a weekend special session there is no stop cron at all; the 17:23 bound
  still applies. *(⚠ CORRECTED the same day, 51b review: this said it "only
  costs time". It did not: a restart between about 17:15 and 17:45 skipped the
  attempt and slept to the next day, losing the day's verification. The
  Evening attempt row now retries at 17:50 (17:45 until the second 51b review),
  so on such a day it costs the wait to 17:50, not the day.)*
- The paged marker lives in `data/state/daily/` on the box's disk. A process
  that pages and then loses the marker write (full disk) lets a later process
  page again the same day (loud). A process killed between the page and the
  marker write likewise pages again. A page that never reached the operator
  (CloudWatch or SNS down) is still recorded as paged: the marker records that
  the `error!` was emitted, not that it was read.
- A process killed by the scheduled stop during the evening wait has already
  given the day's notice; the day is then verified by nobody and the S3 hold
  ceiling applies, as before.
- *(Added the same day, third 51b review.)* Every bound is computed from the
  wall clock read in whole seconds, rounded down, while the timeout instant
  is taken from the monotonic clock at the real sub-second moment. An attempt
  sized to end exactly at 17:23 (a shrunk budget, or the fourth worst-case
  attempt) can therefore end up to one second later, still 119 s before the
  17:25 window (**Limitation**, Verified by reading the code). The same
  persist bound is exact only to the CPU time between its clock reading and
  the flush call (one append, microseconds).
- The four-attempt fit has zero slack (it ends exactly at 17:23). On a day
  where every attempt hangs to its timeout, the first start's sub-second
  fraction plus timer lateness can make attempt 3 read one second late, so it
  is decided last and attempt 4 never runs: one fewer retry, never a later end
  (**Risk**, rare: it needs every attempt to time out and the drift to cross a
  second boundary; Assumed under 1% of such days). Not fixed here: rounding
  the start up would need slack in the fit, which moves the 760 s interval
  and every pinned start time.
- A late first attempt whose budget is shrunk (room between 120 s and the
  full budget) runs, usually ends `incomplete` when the run needs more than
  the room, is decided last, and pages; it does NOT get the 17:50 evening
  attempt, while a start a few minutes later is skipped and does
  (**Limitation**, by the 120 s floor, not by whether a run can finish).
  Recorded, not changed here: giving a failed shrunk attempt the evening
  attempt changes the page timing this section fixes.

**What a PR that violates §12.15.8 looks like (REJECT):** an attempt that starts before the 17:25 scheduled-stop window and can end after 17:23 (beyond the whole second the wall clock is read in, Honest limits); an attempt with no `tokio::time::timeout`; an audit persist that starts a flush whose worst case (`flush_worst_case`, of the buffer that flush sends) ends after the attempt's deadline, or writes the marker past it; a persist deadline that is not the timeout's own instant; a day whose only attempt was skipped for time that neither pages nor finds today's paged marker (a silent unverified day); paging a final failure while today's paged marker exists; reporting a skipped day only after the evening wait; ending the day on a skip without the 17:50 evening attempt, or waiting for it more than once; starting the evening attempt, or an unshrunk after-window attempt, before `XVERIFY_EVENING_START_SECS_OF_DAY_IST`, or moving the start-watchdog `stop_check` or `curfew_check` cron without the pinned constants moving with it; counting a deliberate deadline stop of the audit persist on `tv_dhan_feed_xverify_persist_errors_total`, `tv_dhan_live_xverify_audit_rows_discarded_total` or any other counter a §2.10 loss-group filter reads; lengthening `attempt_max_secs` (token wait, persist margin, or the default budget) without re-checking the four-attempt fit to 17:23; deciding the last attempt from the attempt's end time, or revising it after the attempt; a bound written as a literal instead of derived from `shutdown_class`; writing the marker from a run cut short by a shrunk budget or a timeout; a new alarm, filter or page source for these lines without its own dated row in the noise lock.

### §12.15.9 — 2026-10-06: a failed fetch never hides a real divergence, and the end-of-session excuse is derived and never Clean

**The verbatim owner approvals (2026-10-06, typed directly in-session — preserve EXACTLY, typos included):**

> "Go ahead with whatever you want dude"

> "See do everything whatever is recommended dude okay?"

> "Bro ensure to fic and resolve everything and merge and deployed ude okay"

Given in direct response to the recommended cross-verification hardening list
(plan ITEM 51, `.claude/plans/active-plan-feed-hardening.md`). This section is
sub-item **51c** and is recorded HERE before the code, per the rule-file-first
law. It changes how a finished comparison is judged and which end-of-session
minutes are excused. It does not change when the check runs, what it fetches,
the marker rule (§12.15.7), the time bounds (§12.15.8), the divergence page,
the alarms, their filters, or the hold ceiling.

**The gap (Verified by reading the code at `145276dad`).**
- The verdict read `if degraded { partial } else if real { diverged }`, and
  `degraded` was set by ONE failed vendor fetch out of ~868 or by the run
  budget running out. A day with real price differences or real lost minutes
  was therefore recorded `partial` whenever any fetch failed: the failure hid
  the finding.
- The end-of-session excuse was the literal `TAIL_UNSEALED_MINUTES = 2`
  (15:38 and 15:39), written for the old 15:31 run. A quiet instrument's
  bucket seals only once the catch-up cutoff (`min(watermark, wall)` minus
  `CATCHUP_LATENESS_MARGIN_SECS`, 240 s) passes its end. The watermark is
  the newest folded trade stamp, and once frames stop at the close the
  cutoff stops moving: a read at 15:41 and a read at 17:00 see the same
  buckets sealed. With the last folded trade at 15:39 the cutoff is 15:35,
  so the 15:35 to 15:39 buckets can still be open, and three of them sat
  outside the literal two. They were counted as real loss.
  *(Corrected in review the same day: the first text said the cutoff is "at
  the 15:41 read at most 15:37" and that the window covers "the one minute
  between the close and the run". The run time does not move the cutoff;
  the newest folded trade stamp does.)*
- An excused minute left the day `clean`, so a day whose last minutes were
  never checked read as fully verified.

| Aspect | Locked value |
|---|---|
| Verdict inputs | `rest_incomplete` = the run budget ran out or at least one vendor fetch failed; `missing` = `judged`, or `live_truncated` when the live read hit its row cap (it reads `ORDER BY ts ASC LIMIT`, so the cap cuts the END of the day); `late` = `Strict` or `Excuse { sealed_through }` |
| Real finding | `cells_diverged > 0`, or (`missing` is `judged` and a traded or index minute is missing from our side outside the excused window) |
| Outcome, something compared | real → `diverged`; else `rest_incomplete`, not judged, `missing_rest > 0`, `late_excused > 0` or `missing_live_unjudged > 0` → `partial`; else `clean` |
| Outcome, nothing compared | unchanged: `degraded` when `rest_incomplete` or not judged, else `blind` (rows seen) or `no_data` |
| Why a failed fetch cannot hide anything | a target whose vendor fetch failed has no vendor bars, so it can add only `missing_rest`, never a false `missing_live`. The truncated live read is the one input this run can DETECT that fakes a missing live minute, so it alone turns missing-minute judging off. It is NOT the only input that can fake one: until plan item 51d, a sealed bar that is not yet readable when the read runs (still queued for the seal writer, staged in a spill file after a QuestDB outage, or ACKed but not yet applied by QuestDB's WAL), and a live row the read skips as malformed (counted on the `finished` line as `malformed_rows`), each read as a judged `missing_live`, anywhere in the day, and the day reads `diverged` (see the Honest limits) |
| Late window | `LATE_SEAL_WINDOW_MINUTES = (CATCHUP_LATENESS_MARGIN_SECS + LAST_FOLDED_TRADE_SLACK_SECS) / 60`, rounded up: **5** today ((240 + 60) / 60, 15:35 to 15:39). `LAST_FOLDED_TRADE_SLACK_SECS` = 60 is how far before the close the feed's newest folded trade stamp may stop: the window covers every unsealed bucket only when that stamp is at or after 15:39:00. That is **Assumed**, not measured or checked. The read time does not enter: the cutoff follows the watermark, not the run. Compile-time asserted to cover the margin plus that slack. `TAIL_UNSEALED_MINUTES` is deleted |
| `Excuse` | `Excuse { sealed_through_secs_of_day: None }` excuses the last `LATE_SEAL_WINDOW_MINUTES` session minutes; `Excuse { sealed_through_secs_of_day: Some(t) }` excuses every session bucket that ends after `t`. Either way only a minute AFTER the instrument's own last live minute is late: a later live bar of the same instrument means its tick closed the bucket, so a gap before it is judged like any other (third review round 2026-10-10). A traded or index minute missing there is counted in `late_excused` with cell kind `late_excused`, is not real, and holds the day at `partial` at best |
| `Strict` | no minute is excused. A traded or index minute missing anywhere, 15:38 and 15:39 included, is `missing_live` and real |
| Not judged | a traded or index minute missing from our side is counted in `missing_live_unjudged` with cell kind `missing_live_unjudged`, is not real, and holds the day at `partial` at best. A not-judged minute is never also counted as excused |
| A zero-volume minute | a non-index minute Dhan printed with volume 0 is never real, in or out of the window: it stays `missing_live` (`missing_live_zero_volume`), as since §46b |
| Production today | the spot check and the §12.15.6 option pass both judge with `Excuse { sealed_through_secs_of_day: None }` and `rest_incomplete`/`missing` from the run. Plan item 51d replaces `None` with the published seal progress and uses `Strict` when the live side is known final |
| Persistence | the daily table gains `late_excused LONG`, `missing_live_unjudged LONG`, `missing_judgeable SYMBOL` (`judged` / `live_truncated`) through `ALTER ADD COLUMN IF NOT EXISTS`; the cell audit gains kinds `late_excused` and `missing_live_unjudged`. DEDUP keys unchanged. The `tail_unsealed` column and cell kind are KEPT for history and written 0 from this change. *(Review, same day:)* the daily table also gains `attempt_at TIMESTAMP` and `run_complete BOOLEAN`, and the cell audit `attempt_at TIMESTAMP`, through the same self-heal; `attempt_at` is ONE wall-clock reading per attempt (IST), written on that attempt's daily row and on every cell it writes (the §12.15.6 option pass stamps its own cells the same way); `run_complete` is the attempt's `run_is_complete`, the value the marker decision uses. Neither is in a DEDUP key |
| Page, alarms, marker, S3 | unchanged. `xverify_diverged` stays price-only (`is_catastrophic_divergence` untouched). `partial` and `diverged` are both measured, so the marker and the §12.15.2 hold behave exactly as before. No new alarm, filter, page source or EMF name |

**Behaviour changes, recorded (Verified by reading the code; the size of each is Unknown until the daily table is queried).**
- Some days move from `partial` to `diverged`: a real finding no longer hides
  behind a failed fetch. Nothing reads `outcome` except the daily table, and
  the S3 gate reads `is_measured`, which covers both.
- The daily DEDUP key includes `outcome`, and every attempt of a day writes
  its daily row at the same deterministic `ts`, so two attempts that read
  differently leave two rows for the day instead of one. *(Corrected in
  review the same day: this said only "a re-run of an old day". The common
  case is the SAME-DAY retry: an attempt with a failed fetch or a spent budget
  persists its rows and is retried, and the retry can read differently. Such
  pairs existed before this change (`partial` then `clean`, `degraded` then
  `clean`); this change adds `diverged` then `partial`, for a sealed bar not
  yet readable at the first read that the retry reads.)* Cells behave the
  same way: a finding an earlier attempt wrote and the retry did not (the bar
  became readable) stays in the cell audit. The day's verdict: if ANY daily
  row of the day reads `diverged`, the day is `diverged` and its row is the
  newest `diverged` one; it is also `diverged` when any real spot cell of the
  day exists (below), because an attempt's persist can stop after flushing
  some cells and before its daily row (the §12.15.8 deadline stop or a failed
  batch flush: round-4 review 2026-10-10); otherwise it is the row with the
  newest `attempt_at`. `run_complete` says whether that attempt was complete (at
  most 5% of its vendor fetches failed, budget not spent, live read not
  truncated). *(Corrected in review 2026-10-10: this said "the daily row with
  the newest `attempt_at`", which let a retry hide a divergence. Attempt 1
  finds a price difference on target X but more than 5% of its fetches
  fail, so it is not complete and is retried; on the retry X's own fetch
  fails, X adds only `missing_rest`, and the retry reads `partial` (and may
  write the marker, since up to 5% of fetches may fail). Newest-wins then reports `partial` with no divergent
  cell: `rest_incomplete` hiding a price divergence at day level, the case
  this section forbids. A later attempt therefore never outranks an earlier
  `diverged` one whose rows reached the database (see the Honest limits for an
  attempt whose persist stopped before its first flush). The cost until 51d: a `diverged` caused by a sealed bar not
  yet readable at the first read stays the day's verdict even when the
  retry read it; the newer row shows what the retry saw.)* The stamps order
  the writes; they do not split the findings by attempt. Neither key carries
  the attempt, so an attempt that finds a cell again overwrites it (values and
  stamp), and two attempts with the same `outcome` share one daily row with
  the later stamp and counts. A cell's `attempt_at` is therefore the LAST
  attempt that wrote it, and a finding no later attempt re-found keeps its
  earlier stamp, which may match no surviving daily row (also the case for
  cells of an attempt whose persist stopped before its daily row). So the
  day's real findings are every `diverged` cell of the day and every
  `missing_live` cell whose Dhan minute traded (`rest_volume > 0`) or is an
  index, whatever its stamp (a zero-volume non-index minute stays
  `missing_live` and is never real, per the row above). The §12.15.6 option
  pass stamps its own cells (segment `NSE_FNO`) and writes no daily row, so
  its cells are not part of the day's verdict; the spot targets are `IDX_I`,
  `NSE_EQ` and `BSE_EQ`. *(Corrected in the
  second review round 2026-10-10: the first correction said "that row's
  findings are the cells with the same `attempt_at`" and called unmatched stamps leftovers of a failed persist,
  which drops a real divergence an earlier `diverged` attempt found and a
  later `diverged` attempt did not re-find.)*
  The marker and the S3 hold are unchanged: they follow the attempt that wrote
  the marker, which is always the last one that ran that day.
- Some days move from `clean` to `partial`: a day whose only gap was a traded
  or index minute at 15:38 or 15:39, after that instrument's last live
  minute, read `clean`; it now reads `partial` with `late_excused > 0`.
- Some days move from `clean` to `diverged`: a traded or index minute missing
  at 15:38 while the same instrument has a live 15:39 bar was excused as
  `tail_unsealed`; it is now judged `missing_live`, because the later bar's
  tick closed the 15:38 bucket (round-4 review 2026-10-10).
- Some days move from `diverged` to `partial`: a traded or index minute
  missing at 15:35 to 15:37, after that instrument's last live minute, which
  may only have been unsealed, is now excused rather than counted as loss.
- A missing zero-volume non-index minute at 15:38 or 15:39 moves from
  `tail_unsealed` to `missing_live_zero_volume`; it was never real and still
  is not.

**⚠ Honest limits (Rule 11).**
- The day's verdict (the reader rule above) is a rule for a READER, not a
  value the code stores: nothing in the process folds the cell audit into the
  daily row. A vacuous retry (`degraded`, `blind`, `no_data`) is the newest row
  and can shadow an earlier measured `partial` or `clean`; and a day whose live
  side lost every minute reads `blind` or `degraded`, not `diverged`, though
  its traded `missing_live` cells make the day `diverged` under the reader rule
  (unless the read was truncated: those cells are `missing_live_unjudged`).
  Runbook §4 says how to read both (round-4 review 2026-10-10).
- The reader rule sees only rows that reached the database. An attempt whose
  persist stopped before its first flush (the §12.15.8 deadline stop) leaves
  no daily row and no cell; if it found a divergence and a later attempt could
  not re-judge it, the day reads `partial`. Its only trace is the `finished`
  line and the unpaged `xverify_persist_stopped_at_deadline` warning (round-5
  review 2026-10-10).
- `Excuse { sealed_through_secs_of_day: Some(t) }` takes `t` as given: a `t`
  before the session open would excuse every late-window candidate. Only
  `None` is built today; plan item 51d must bound `t` before it passes one.
- Until 51d, a REAL loss of a traded or index minute at 15:35 to 15:39,
  after that instrument's own last live minute, is never judged: the day
  reads `partial`, never `diverged`, for it (a gap before a later live bar of
  the same instrument is judged, round 3). Price
  differences in those minutes (present on both sides) are still judged.
- Until 51d, a sealed bar that is not yet readable when the read runs
  (queued for the seal writer, staged in a spill file not yet replayed, or
  ACKed but not yet applied by QuestDB's WAL, whose apply lag has been
  measured climbing through the session) is a judged `missing_live` wherever
  it falls in the day, not only in the excused window, and so is a live row
  the read skips as malformed (`malformed_rows` on the `finished` line). A
  traded or index minute missing for either reason reads as real loss and
  the day reads `diverged`. This change makes that larger: such a day used
  to read `partial` whenever any vendor fetch failed, and now reads
  `diverged`. Before treating a `diverged` day as packet loss, check
  `malformed_rows`, the WAL apply lag and the spill directory for that day
  (pinned by
  `a_live_bar_unreadable_at_the_read_is_judged_missing_and_diverged_until_51d`).
- Rows written before this change have no `attempt_at` (it reads null), so for
  those days the attempts cannot be ordered and every row of the day must be
  read. `attempt_at` is the wall clock: a backward clock step of more than the
  gap between two attempts (at least a few minutes) would order them wrongly.
  A day re-run by a later process stamps the time of that re-run, which is
  newer than every earlier attempt, as intended.
- A truncated live read judges no missing minute for the whole day, including
  minutes early in the day that the read did return.
- The excused window is the derived constant, not the actual seal progress of
  that day (51d).
- A feed whose newest folded trade stamp stops more than
  `LAST_FOLDED_TRADE_SLACK_SECS` (60 s) before the close (sockets down from
  15:38:40, or sparse closing stamps) leaves buckets before 15:35 unsealed at
  the read; a traded minute missing there is counted as real and the day
  reads `diverged` for a minute that was only unsealed, not lost. Until 51d
  replaces the window with the published seal progress.

**What a PR that violates §12.15.9 looks like (REJECT):** a literal count of excused end-of-session minutes, or a late window not derived from the catch-up margin; letting `rest_incomplete` (a failed fetch or the budget) hide a judged missing minute or a price divergence; an excused or unjudged minute that leaves the day `clean`; any input that turns a `diverged` day into anything else, a later attempt included (a reader rule that lets a newer non-`diverged` row outrank a `diverged` one); excusing a minute under `Strict`; excusing a minute missing before a later live bar of the same instrument; changing `is_catastrophic_divergence` or any page under cover of this section; dropping the `tail_unsealed` column or kind; dropping `attempt_at` or `run_complete`, reading `attempt_at` more than once per attempt, or putting either in a DEDUP key; a new alarm, filter or page source for these findings without its own dated row in the noise lock.

### §12.15.10 — 2026-10-06: the check reads our candles only once they are sealed and saved

**The verbatim owner approvals (2026-10-06, typed directly in-session — preserve EXACTLY, typos included):**

> "Go ahead with whatever you want dude"

> "See do everything whatever is recommended dude okay?"

Given in direct response to the recommended cross-verification hardening list
(plan ITEM 51, `.claude/plans/active-plan-feed-hardening.md`). This section is
sub-item **51d** and is recorded HERE before the code ships, per the
rule-file-first law. It changes WHEN an attempt reads `candles_1m` and how it
judges the end-of-session minutes. It does not change when the check fires,
what it fetches from the vendor, the marker rule (§12.15.7), the time bounds
(§12.15.8), the verdict rules (§12.15.9), the divergence page, the alarms,
their filters, or the hold ceiling.

**The gap (Verified by reading the code at `164f11aee`, recorded in §12.15.9's
Honest limits).** The read ran at the fire time whatever the live side's
state. A bar the fold had sealed but that was still queued for the seal
writer, staged in a spill file after a QuestDB outage, or ACKed but not yet
applied by QuestDB's WAL read as a judged `missing_live`, anywhere in the day,
and the day read `diverged` for a minute that was never lost. The excused
end-of-session window was the derived constant, not the day's real seal
progress.

| Aspect | Locked value |
|---|---|
| Live-final instant | `LIVE_FINAL_SECS_OF_DAY_IST` = close + `CATCHUP_LATENESS_MARGIN_SECS` + `CATCHUP_SEAL_INTERVAL_SECS` = **15:44:05** today. Compile-time asserted after the run instant, inside the token wait, and at or after the close plus `MEASURED_MAX_DELIVERY_LAG_SECS` |
| Published seal progress | `dhan_feed_stack::CATCHUP_PROGRESS`, one `AtomicU64`: the floor cutoff of the last COMPLETED catch-up sweep (fold seconds) and the UTC second it completed. One Release store per completed sweep, never per tick |
| Barrier 1: drained | the seal writer's last drain (`seal_writer_loop::last_seal_drained_unix_secs`) is STRICTLY after the reference sweep (the first sweep that reached the latest floor, never earlier than the live-final instant); then no seal spill file for today is staged (`seal_spill::staged_production_spill_records_for_day`). A parked replay file reads as its own reason (`seal_writer_task::parked_replay_files`); a folder that cannot be listed reads as pending (fail closed) |
| Barrier 2: applied | after barrier 1, ONE snapshot of `candles_1m`'s `sequencerTxn` from `wal_tables()` (shared `wal_suspension_watcher::fetch_wal_tables`), then `writerTxn` at or past it. An error or timeout reads not applied. A new floor value re-arms both barriers, except that once a floor at or past the close is seen the reference stays at the sweep that crossed it (every session bucket is sealed by then). A barrier that fails after the snapshot drops it, and a fresh one is taken once the barriers hold again *(review, 2026-10-10)* |
| Completeness | `Final`: a sweep completed at or after the live-final instant with a floor at or past the close. Decided at the deadline otherwise: `Frozen { t }` when the floor stayed below the close and unchanged since the first sweep after the live-final instant; `Moving { t }` when it moved; `Unknown` with no sweep of today after the live-final instant. The first sweep after the live-final instant is kept across the day's attempts in this process, so `Frozen` means unchanged since then, not during one attempt *(review, 2026-10-10)* |
| The wait | runs beside the token wait (`tokio::join!`) under the same bound (`TOKEN_WAIT_POLL_SECS × TOKEN_WAIT_MAX_POLLS` = 300 s, capped at the attempt deadline), so an attempt's longest duration is unchanged. Sleeps until the live-final instant, then samples every `READINESS_POLL_SECS` (5 s). A day that is no longer today reads final and applied. At the deadline, when the barriers do not hold for the newest floor but held for an earlier one, the wait reports that earlier floor as applied, and completeness is judged on it (its bars are saved; the minutes after it are not yet sealed). A probe client that cannot be built reads not applied *(review, 2026-10-10)* |
| Read plan (not the last attempt) | not applied or seals pending → retry with its reason, no vendor call, no persist, no marker, no page; `Final` → `Strict`; `Frozen { t }` → excuse after `t`; `Moving` → retry `live_not_final`; `Unknown` → `Strict`, and if a traded or index minute is missing in the late window, keep only the vendor tape and retry `live_not_final` (no daily row, no findings, no marker; a price divergence still pages) |
| Read plan (the last attempt) | never retries. Not ready → read with missing-minute judging OFF (`missing_judgeable` = `not_ready_seals_pending` / `not_ready_seal_spill_parked` / `not_ready_not_applied`), prices still judged, and an uncoded-page `warn!` `xverify_unsettled_final`; `Final` → `Strict`; `Frozen` or `Moving { t }` → excuse after `t`; `Unknown` → judging off (`not_ready_completeness_unknown`) |
| Excuse after `t` | `LateWindowPolicy::excuse_after(t)` clamps `t` into `[close − LATE_SEAL_WINDOW_MINUTES, close]`: a floor frozen before the derived window is an outage to judge, never a bucket waiting to seal. This bounds the `t` §12.15.9 left unbounded |
| Option pass (§12.15.6) | reads with the spot attempt's last readiness: not ready → skipped (`tv_dhan_xverify_option_pass_total{outcome="skipped_not_ready"}`, `info!`); `Final` → `Strict`; `Frozen` or `Moving { t }` → excuse after `t`; `Unknown` → the derived window. Run alone, it waits itself, at most 300 s |
| Retry reasons | `AttemptFailure` gains `live_not_final`, `live_not_applied`, `seals_pending`, `seal_spill_parked`, counted on `tv_dhan_xverify_retries_total{reason}` and logged as the uncoded-page `warn!` `xverify_attempt_not_ready`. A day whose last attempt still fails pages `xverify_failed` as before |
| Persistence | the daily row's `missing_judgeable` gains the four `not_ready_*` values. No new column, no DEDUP change |
| Page, alarms, marker, S3 | unchanged. No new alarm, filter, page source or EMF name |

**Behaviour changes, recorded (Verified by reading the code; the size of each is Unknown until the daily table is queried).**
- The first attempt reads no earlier than 15:44:05 IST, not 15:41.
- A day whose bars were still queued, spilled or unapplied at 15:41 no longer
  reads `diverged`: the attempt retries, or on the last attempt reads with
  missing-minute judging off (`partial` at best).
- A minute after the instrument's last live minute and after the day's real
  seal floor is excused only up to that floor, so a day whose seal reached
  the close judges 15:35 to 15:39 strictly.

**⚠ Honest limits (Rule 11).**
- A frozen floor below the close still excuses the minutes after it: the day
  reads `partial`, never `clean`, and a real loss there is not judged.
- The spill check counts every staged seal spill record for the day, not
  only `candles_1m`'s, and the seal DLQ is not checked: a seal sent to the DLQ
  is not in `candles_1m` and its minute still reads as a judged
  `missing_live`.
- The parked-file count is process-wide; one replay runs in production.
- A live row the read skips as malformed still reads as a judged
  `missing_live` (§12.15.9).
- With no seal writer running (lane off), every attempt reads seals pending
  and the last one reads with judging off.
- `candles_1m`'s apply lag is not measured; a QuestDB that never applies
  through the snapshot within 300 s makes every attempt retry until the last.
- On the tape-only retry, the `measured` runs counter has already counted the
  attempt.
- The day's first sweep after the live-final instant lives in this process
  only: after a restart, `Frozen` is judged from the new process's first
  sample.

**Note 2026-12-24 (times only, no rule change):** the session close moved from 15:40 to 15:45 IST on 2026-12-07 and every bound here is derived from it, so the check fires at 15:46 and the live-final instant is **15:49:05 IST**. Read 15:41 and 15:44:05 in §12.15.10 and §12.15.12 that way; the 16:23 end bound and the 16:30 stop did not move, so the room before them is five minutes less.

**What a PR that violates §12.15.10 looks like (REJECT):** reading `candles_1m` before the live-final instant; a drained check that accepts the same second as the reference sweep; skipping the spill, parked-file or WAL barrier, or failing open when one cannot be read; judging missing minutes on the last attempt while the live side is not ready; retrying on the last attempt; an excuse floor outside `[close − LATE_SEAL_WINDOW_MINUTES, close]`; writing a daily row, findings or the marker on the tape-only retry; letting the readiness wait lengthen an attempt past its deadline; publishing seal progress from the per-tick path; a new alarm, filter or page source for the readiness reasons without its own dated row in the noise lock.

### §12.15.11 — 2026-10-11: what a missing-minutes page would have said, stored in shadow

**The verbatim owner approvals (preserve EXACTLY, typos included):**

> "Go ahead with whatever you want dude" (2026-10-06)

> "See do everything whatever is recommended dude okay?" (2026-10-06)

> "dude meanwhiel check teh rbanches and fix and rezoleve evrythign previously which we have drafetyd as defects issues gaps criticialiteis findigs as well along with emrgign and pr mergign and deployign as well now dude oaky?" (2026-10-11)

The 2026-10-06 approvals cover plan ITEM 51 (`.claude/plans/active-plan-feed-hardening.md`);
this section is sub-item **51h** and is recorded HERE before the code ships, per
the rule-file-first law. It adds one stored column and changes nothing else:
not the verdict, not the marker, not any page, alarm, filter or EMF name.

**The gap.** 51j (the missing-minutes page) needs a measured baseline of how
often such a page would fire before it can be wired. Nothing recorded that.
51d already made an unsettled run judge no missing minute (§12.15.10), and
51c already stores unjudged minutes as their own cell kind
(`missing_live_unjudged`); the would-page record was the missing half.

| Aspect | Locked value |
|---|---|
| Column | `dhan_live_crossverify_daily.missing_minutes_would_page BOOLEAN`, through the existing `ALTER ADD COLUMN IF NOT EXISTS` self-heal, OUTSIDE the DEDUP key. Never on the cell audit |
| The rule (`would_page_on_missing_minutes`) | `true` only when missing minutes were judged on the run AND either (a) a minute Dhan shows traded is missing from our side (`missing_live_traded > 0`), or (b) an index missed at least `WOULD_PAGE_MIN_INDEX_RUN_MINUTES` (2) CONSECUTIVE minutes on each of which Dhan's bar moved (high ≠ low). A flat minute, a minute present on our side, or a minute of another instrument ends a run |
| Never counted | excused late minutes (`late_excused`), unjudged minutes (`missing_live_unjudged`), zero-volume non-index minutes, `missing_rest`, price divergence |
| Unsettled run | a truncated live read or any `not_ready_*` reason (§12.15.10) writes `false` |
| Cost | O(1) per missing minute inside the existing comparison walk; one more BOOLEAN field per daily row |
| Page, alarms, marker, verdict | unchanged. Nothing reads the column to page |

**Measuring query** (run after a few sessions, before 51j):
`SELECT trading_date_ist, outcome, missing_judgeable, missing_minutes_would_page, attempt_at FROM dhan_live_crossverify_daily WHERE trading_date_ist > dateadd('d', -30, now()) ORDER BY trading_date_ist, attempt_at`.

**⚠ Honest limits (Rule 11).**
- The "moving" test reads Dhan's own bar range only; an index that printed
  one value for a whole minute while we held nothing is not counted (Assumed
  rare; a run of moving minutes on either side of it still counts).
- The rule is the proposed page rule, not a measured one: the two-minute
  index run is chosen so one late-sealed bucket does not page, and is
  re-judged against the measured baseline in 51j.
- A live row the read skips as malformed still reads as a judged missing
  minute (§12.15.9), so it can set the shadow too.
- The column is per attempt: a day with several attempts has several rows;
  read it with the §12.15.9 reader rule.

**What a PR that violates §12.15.11 looks like (REJECT):** putting the column in a DEDUP key; paging, alarming or filtering on it without 51j's own dated noise-lock section; counting an excused or unjudged minute; writing `true` on a run that could not judge missing minutes; letting the shadow change the verdict or the marker.

### §12.15.12 — 2026-10-21: the box stops at 16:30, so every cross-verification bound moves one hour earlier

**The verbatim owner text (2026-10-21, ~18:40 IST, recorded as Quote 37 in `daily-universe-scope-expansion-2026-05-27.md` §0 — preserve EXACTLY, typos included):**

> "bro now we can run our server same time rigth dude startign 8.30 am till 4 pm or 4.30 pm woudl be fine dude tell me dude okay?"

Quote 37 moves the daily stop 17:30 → **16:30 IST** and says "the cross-verification end bound and the stop-check move with the stop" (plan ITEM 64, `.claude/plans/active-plan-feed-hardening.md`). §12.15.8 fixes 17:23 and 17:50 in its REJECT list, so this row is recorded HERE before the code, per the rule-file-first law. It changes only the clock times below. It does not change what the check compares, the readiness barriers (§12.15.10), the verdict rules (§12.15.9), the marker rule (§12.15.7), the timeout and persist-bound mechanism, the page, the alarms or their filters.

| Bound | Before (§12.15.8) | After (this row) | How it is derived |
|---|---|---|---|
| Scheduled daily stop | 17:30 (63,000) | **16:30** (59,400) | `shutdown_class::SCHEDULED_DAILY_STOP_SECS_OF_DAY_IST`, pinned by test to `main.tf` `daily_stop` `cron(0 11 ? * MON-FRI *)` |
| Scheduled-stop window | 17:25–17:45 | **16:25–16:45** | stop − 300 s, stop + 900 s |
| Deadline | 17:24 | **16:24** (59,040) | window start − 60 s (unchanged rule) |
| End bound | 17:23 (62,580) | **16:23** (58,980) | deadline − 60 s (unchanged rule) |
| `stop_check` | 17:45, `cron(15 12 …)` | **16:45**, `cron(15 11 ? * MON-FRI *)` | stop + 900 s, pinned to the cron |
| Evening attempt start | 17:50 | **16:50** (60,600) | `stop_check` + 300 s (unchanged rule) |
| Curfew check before the evening start | 17:35 | **16:35** | hourly `cron(5 * * * ? *)`, 15 min before 16:50 |
| Retry interval | 760 s | **760 s (unchanged)** | |
| First read | ≥ 15:44:05 | **≥ 15:44:05 (unchanged)** | §12.15.10 |

**Worst case that still fits (Verified by arithmetic from the constants):** the run fires 15:41:00; the token and readiness wait (≤ 300 s, the first read no earlier than 15:44:05) ends by 15:46:00; the 600 s run budget by 15:56:00; the 60 s persist margin by **15:57:00**. That is 26 minutes before the 16:23 end bound and 33 minutes before the 16:30 stop. The compile-time fit is now ONE worst-case attempt (56,460 + 960 = 57,420 ≤ 58,980), replacing §12.15.8's four-attempt fit.

**⚠ Honest limit, stated because it is the cost of this change (Risk):** with the retry interval kept at 760 s, a second worst-case attempt cannot fit: 15:57:00 + 760 s + 960 s = 16:25:40, past 16:23. `attempt_is_last` decides from the latest possible end, so **the 15:41 attempt is decided last and a normal day gets no same-day retry before the stop** (it had up to three). A failed day pages `xverify_failed` at its end, as any last failure does. The 16:50 evening attempt still runs only for a day whose only attempt was skipped for time, unchanged. The box is often still up after 16:30 on the Quote 31 drain hold, but no attempt is started between 16:23 and 16:50, by the rules above. Two attempts would fit only with an interval of at most 600 s (zero slack); that is a separate decision and is not taken here.

**What a PR that violates §12.15.12 looks like (REJECT):** every §12.15.8 REJECT row, read with 16:23 for 17:23, 16:25 for 17:25, 16:45 for 17:45 and 16:50 for 17:50; a bound written as a literal instead of derived from the one stop constant; moving the stop cron, the `stop_check` cron or the curfew cron without the pinned constants moving with it; claiming same-day retries that the 16:23 bound no longer leaves room for.

**⚠ CORRECTED 2026-12-24 (audit) — the 2026-12-08 close move (15:40 → 15:45 IST, `websocket-connection-scope-lock.md` "2026-12-08") changed these times and was never recorded here.** Read every older row of §12.15 with them:

| Item | Written above | Now |
|---|---|---|
| The run fires | 15:41 | **15:46** IST |
| First read of our candles | ≥ 15:44:05 | **≥ 15:49:05** |
| Session minutes per instrument (`SESSION_MINUTES`) | 385 | **390** |
| Excused end-of-session window (`LATE_SEAL_WINDOW_MINUTES`, still 5) | 15:35 to 15:39 | **15:40 to 15:44** |
| Worst case of one attempt | ends 15:57:00 | **ends 16:02:00**, still before the 16:23 end bound |

The bounds of this section (16:23, 16:24, 16:25, 16:45, 16:50) are unchanged. A restart of the app re-runs today's check only while an attempt still fits, so before about 16:15 IST, and never after a terminal coverage refusal (§12.15.14).

### §12.15.13 — 2026-10-30: the check reads the day's own targets when it fires, and records how much of the session they were subscribed for (plan item 51e)

**Authority.** The owner's 2026-10-06 approval of plan ITEM 51 ("Go ahead with whatever you want dude", "See do everything whatever is recommended dude okay?"), whose fifth finding was "targets fixed at boot"; the coordinator relayed the owner's 2026-10-30 instruction to build 51e to 51g. Recorded HERE before the code ships, per the rule-file-first law. It changes WHICH instruments the check targets and adds three columns. It does not change what a comparison compares, the verdict rules (§12.15.9), the readiness barriers (§12.15.10), the clock bounds (§12.15.12) or any alarm.

**The gap (Verified by reading `origin/main` at `c309f59`).** The targets were built once, from the set the process booted with. A session that booted on the four index ids and widened to today's list later (audit D3b) checked only the four indices; a restart checked only what the new process subscribed.

| Aspect | Locked value |
|---|---|
| Day record | `data/instrument-cache/main-feed-spot-<YYYY-MM-DD>.json`, one per IST day, kept 10 days (`DAY_RECORD_KEEP_DAYS`, compile-time asserted above the hold ceiling plus 3) |
| Written by | a daily recorder, once per IST day from 08:00 until the 15:30 close (never at night, never after the close), writing every set the process holds (its boot set, and today's list once a widen finishes), stamped at the later of the boot and 08:00; and the end of a widen (today's list, stamped when the widen finishes). A process alive across midnight records the new day too. A failed write (here or at the end of a widen) is retried every 60 s (`DAY_RECORD_POLL_SECS`) until every held set lands. Each set is written at the later of the second it went on the wire that day and the recorder's first stamp, so a retry never moves a later widen earlier; a clear never erases a failure for a set noted after the retry's snapshot |
| Merge | MIN per composite key `(security_id, segment)` (I-P1-11): a restart never moves an instrument's first second later. Flags OR-merged: `master_listed` (a day list was recorded), `index_fallback` (the four index ids were recorded while master sourcing was asked for) |
| Write | temp file, `sync_all`, `rename`, folder `sync_all`, serialised in-process; at most 25,000 keys; a read refuses a file over 4 MiB, of another day, unparseable or holding a key twice |
| Targets | read when each day's check starts: every recorded instrument the check can target, in `(segment, security_id)` order. No record (or an unreadable one): the boot set, coverage unknown |
| Coverage | `planned` = targets × session minutes (385); `covered` = per target, the session minutes that START at or after its first recorded second. A widen at 15:29 plans 385 and covers 11 |
| Daily row | `planned_instrument_minutes`, `covered_instrument_minutes` (LONG), `coverage_known` (BOOLEAN): ALTER self-heal, outside the DEDUP key |

**Honest limits (Rule 11).**
- The boot stamp is taken at the resolve, a few seconds before the sockets confirm; the widen stamp after its subscribes. Only whole minutes count.
- The record holds the FIRST subscribe of the day; a later gap (a process down mid-session) is not in it.
- A widen that finished short (no room, a connection that did not open) records today's whole list: which instruments landed on the missing room is not known where the widen finishes. Chosen because the alternative, recording nothing, would leave the placed instruments unverified with nothing to say so, and could make a widened day read as the four-index fallback day. The cost: an instrument that was never subscribed reads as missing minutes (a louder finding, never a quieter one).
- A boot after the close records nothing for its day (it captured nothing in the session); the check then reads the earlier processes' record, or reports coverage unknown when there is none.

**What a PR that violates §12.15.13 looks like (REJECT):** targets fixed at boot again; a record keyed on `security_id` alone; a later recording moving a first second later; a widen at 15:29 reading as full coverage; the coverage columns in a DEDUP key; reading the record from the frame drain.

### §12.15.14 — 2026-10-30: a run that did not cover the subscribed universe does not release the S3 hold (plan item 51f)

**Authority.** As §12.15.13; the page side is the owner's 2026-10-30 answer recorded in `dhan-rest-only-noise-lock-2026-07-14.md` §2.5 ("2026-10-30 note (51e/51f/51g)": "Yes, add the 4 reasons (Recommended)").

| Aspect | Locked value |
|---|---|
| Verdict | after the comparison, a `clean` run whose coverage is not full (unknown, short, or the fallback day) reads `partial`. Every other outcome is unchanged; `diverged` is never touched |
| Marker | written only when the §12.15.7 rule holds AND, in order: the day is not the four-index fallback day (`fallback_universe`), its coverage is known (`coverage_unknown`), every planned minute is covered (`coverage_short`) |
| Unfinished widen | when today's check fires while a widen has read today's list and not finished, the record may lack instruments already on the wire: coverage is unknown (`coverage_unknown`), fail closed, with one coded `warn!` (`xverify_widen_unfinished`, no filter) |
| Unsaved record | when today's check fires while a held set this process could not save to the record has not been saved by a retry, coverage is unknown (`coverage_unknown`), fail closed, with one coded `warn!` (`xverify_day_record_write_failed`, no filter) |
| Fallback day | its record holds the four-index fallback and no day list. A day configured for the four indices (master sourcing off) is never a fallback day |
| Retry | the three are TERMINAL: the record cannot change after the session, so the day ends at once, and a refused-day marker (`dhan_live_crossverify_refused`, 7 days) stops the past-day catch-up from fetching the vendor tape for it again, and a restarted process does not run today's check again when it finds it. The archive never reads the refused marker |
| Page | the existing `xverify_failed`, `reason` = the failure, once per IST day through the paged marker. `fallback_universe` names the upstream `live-universe-fallback` alarm. No new alarm, filter, EMF name or page |
| Verdict vs page | the daily row keeps the comparison's verdict (a `diverged` day stays `diverged`); the page reports the held archive, not a new verdict |

**Honest limits.** A late-subscribed traded instrument usually also reads `diverged` (its early minutes are missing), so such a day pages twice when the divergence is catastrophic: once for the divergence, once for the hold. A day held this way archives after `MAX_CROSSVERIFY_HOLD_DAYS`, loudly, as any unrecorded day.

**What a PR that violates §12.15.14 looks like (REJECT):** releasing the hold on short, unknown or fallback coverage; downgrading `diverged`, or any outcome but `clean`; retrying a terminal failure; the S3 gate reading the refused marker; any page beyond the §2.5 note.

### §12.15.15 — 2026-10-30: a day with no run is found and run; a supervisor reports a worker that never did (plan item 51g)

**Authority.** As §12.15.13 and §12.15.14.

| Aspect | Locked value |
|---|---|
| Past days | every trading day 1 to `MAX_CROSSVERIFY_HOLD_DAYS` (3) days back with no day marker and no refused marker, whatever today's marker says, oldest first (the next the archive releases unverified) |
| When | once per IST day per process, from 08:00: before 15:41 for each past day whose worst case (4 attempts and their sleeps) plus a 60 s margin (`PAST_DAY_FIT_MARGIN_SECS`) ends by 15:41, otherwise after today's own check. A pure step table (`worker_step`) decides each move again after every step, so a restart after 15:41 on an already-recorded day still runs the past days, and a process alive across days runs the before-15:41 pass every day. Today's one attempt before the stop (§12.15.12) is never pushed late |
| How | the same day loop, readiness `PAST_DAY`, each day's own record and its own paged marker, so a past day already paged is not paged again. A past day runs at most once per IST day per process, even when the before-15:41 pass ran it and left another day for after the run. No option pass for a past day |
| Supervisor | at 16:24 IST (the deadline) on a trading day, when the worker started before 16:23 or on an earlier day, and nothing reported today (no report in this process, no day marker, no paged marker): pages `xverify_failed` `reason = worker_never_reported` and writes the paged marker. The report day is a maximum, so a past day reported later never hides today's |
| Final-page state | the paged marker of §12.15.8, now also read for past days |

**Honest limits.** A past day's page text says "today" for the day it names (the `today` field carries that day). A box that never runs again inside the hold window gets no catch-up; the archive releases those days after the ceiling, loudly. The supervisor cannot see a worker in a frozen process (the whole process is frozen then).

**What a PR that violates §12.15.15 looks like (REJECT):** a past-day run that can push today's own attempt past its start; checking days past the hold window; paging a past day already paged; a supervisor that pages when the day was recorded or paged, or on a non-trading day.

### §12.15.16 — 2026-10-31 recovery: historical readiness is evidence, not a date assumption

**Current source-work authority and provenance.** The user renewed the paused-work continuation. The coordinator explicitly directed: "unknown/pending evidence must not authorize archive release" and "If the available evidence cannot establish finality, name that limitation and preserve the hold, rather than invent proof." These are coordinator instructions for the authorized correctness recovery, not a fabricated new owner quote or deployment permission. Original51e–51g history and its dated Oct30 authorization remain in the preserved branch57de60ae7.

This intentionally corrects §12.15.10's statement that every non-today date is automatically final and applied. A past date can still have pending replay, staged seals or unapplied QuestDB WAL. The existing readiness source does not provide a date-specific historical finality oracle. Therefore the date-only historical result is unknown/not applied, and an otherwise successful, fully covered historical comparison cannot write the archive-release marker without final/applied evidence. The real marker decision enforces this separately from comparison/persistence/coverage success. Earlier attempts reuse the existing readiness retry path; a last attempt may retain a partial comparison, but it still cannot release the hold. No new failure reason, alarm or metric is added.

This is fail-closed source preparation: with no historical finality oracle currently wired, newly checked historical days keep their hold until an existing exception applies. The maximum hold ceiling and disk-pressure archive exception are unchanged; the hold is not permanent. Existing markers are not deleted or retroactively revalidated. Current-day marker semantics remain unchanged. A future historical oracle requires its own evidence-backed design and tests; a constant `Applied`/`Final` is not an oracle.

The record correction also makes persisted completeness explicit: legacy files without that metadata remain unknown; overflow is sticky when successfully saved; corrupt, oversized, duplicate or invalid-ID/second records are refused rather than replaced. A failed write before persisting uncertainty can still leave an older complete record after restart, and directory sync is best-effort. First-noted target minutes do not prove continuous subscription or delivery.

Calendar scope remains the existing normal-day09:15–15:40 comparison window and regular trading-day predicate. This recovery does not claim Muhurat verification, change schedules/defaults or restore per-minute REST feeds. The supervisor additionally rechecks the actual16:24 wall-clock bound after its bounded re-sleeps, so repeated backward clock changes cannot page early. All exact-candidate execution and deployment results remain pending.

The new supervisor and the worker can reach the final page together. A shared cold-path process lock now covers their actual paged-marker read, report and marker write. When persistence succeeds, the second caller observes the marker and does not page again. A failed marker write retains the existing loud retry behavior; it does not install an in-memory suppression flag. The lock is acquired within the existing off-worker boundary, but the caller can still wait on disk. This is not a cross-process transaction or a guarantee against lost markers, read/write errors, process crashes or repeated pages after persistence failure. The existing single-instance boundary and persisted marker retain their separate roles.

### §12.15.17 (2026-11-16) — shadow split of diverged cells (no verdict change)

**Authority and provenance.** A coordinator-assigned fix from the 16 Nov
audit, recorded HERE before the code ships, per the rule-file-first law. No
new owner quote is claimed: like §12.15.11 it is a stored measurement only,
and it changes nothing a verdict, marker or page reads. Changing any of those
from it needs a fresh dated owner quote recorded in this file first.

**The gap (measured on the box, 16 Nov 2026).** The daily check reports about
187,000 diverged cells a day, and the daily row could not say which of them
are a known vendor shape. Dhan often starts a minute at the previous minute's
last price and files packets by its own clock. Of 123,115 diverged `open`
cells, 115,756 had Dhan's open equal to our previous existing bar's close; of
the `high` cells, 23,605 equalled `max(our high, previous close)`; of the
`low` cells, 22,435 equalled `min(our low, previous close)`; and 11,978 of
12,000 `close` cells lay inside our own `[low, high]`. Index (`IDX_I`) bars
are also absent from Dhan's tape from 15:30 IST, so those minutes land in
`missing_rest`.

| Aspect | Locked value |
|---|---|
| Classifier | `classify_boundary(field, our bar, our previous EXISTING bar of the same instrument, Dhan value, tolerance)`: `open` consistent at our open or our previous close; `high` at our high or `max(our high, previous close)`; `low` at our low or `min(our low, previous close)`; `close` at our close or inside our own `[low, high]` (`WithinBar`: a bound, not proof the two closes are one trade). Integer paise, the comparator's tolerance. An absent previous bar, or any non-finite price on either bar, explains nothing |
| Previous bar | the last live bar of the same `(security_id, segment)` in the comparison's key order: a minute we hold no bar for is skipped, another instrument's bar is never taken. One local, no allocation, O(1) per cell inside the existing walk |
| Columns | on `dhan_live_crossverify_daily`, LONG, through the existing `ALTER ADD COLUMN IF NOT EXISTS` self-heal, OUTSIDE the DEDUP key: `cells_boundary_consistent`, `cells_close_within_bar` (part of the consistent count), `cells_unexplained`, `cells_unexplained_{open,high,low,close}`, `index_missing_rest_closing` |
| Invariant | `cells_boundary_consistent + cells_unexplained == cells_diverged`; the per-field unexplained counts add up to `cells_unexplained` (randomized test) |
| Index closing count | `missing_rest` minutes on `IDX_I` from 15:30 IST to the session end. Counted BESIDE `missing_rest`, which is unchanged |
| Log | the "Dhan 1-minute cross-verification finished" line carries the same eight counts |
| Unchanged | `cells_diverged`, `missing_rest`, the outcome (`decide_outcome`), `is_catastrophic_divergence`, the day marker, the S3 hold, every page, alarm, metric filter and EMF name |

**Measuring query:**
`SELECT trading_date_ist, outcome, cells_diverged, cells_boundary_consistent, cells_close_within_bar, cells_unexplained, cells_unexplained_open, cells_unexplained_high, cells_unexplained_low, cells_unexplained_close, index_missing_rest_closing, attempt_at FROM dhan_live_crossverify_daily WHERE trading_date_ist > dateadd('d', -30, now()) ORDER BY trading_date_ist, attempt_at`.

**⚠ Honest limits (Rule 11).**
- "Consistent" means the vendor value fits a known vendor shape, not that
  our capture is right: our previous close could itself be wrong and still
  explain Dhan's open.
- `WithinBar` is a bound: any price our bar traded through satisfies it.
- The previous bar is our previous EXISTING bar; when we missed one or more
  minutes, Dhan's previous close may be a price we never captured, and the
  cell reads unexplained (keeps more unexplained, never fewer).
- The first minute of an instrument's day has no previous bar, so a diverged
  09:15 `open`, `high` or `low` is always unexplained.
- Rows written before this change carry no value in the new columns.

**What a PR that violates §12.15.17 looks like (REJECT):** using the split to change `cells_diverged`, the verdict, `is_catastrophic_divergence`, the marker, the S3 hold or any page or alarm without a fresh dated owner quote recorded here first; putting any of the columns in a DEDUP key; counting a NaN, infinite or absent neighbour as consistent; taking another instrument's bar as the previous bar; dropping `index_missing_rest_closing` minutes from `missing_rest` or excusing them from the verdict.

### §12.15.18 — 2026-12-24: four audit corrections to the 1-minute check (no new page, alarm or table)

**Authority.** Corrections from the 24 December 2026 audit, inside §12.15 as already authorized; no owner quote is claimed. None loosens a check, a marker rule or the S3 hold.

| Aspect | Value |
|---|---|
| A vendor tape that stops part-way | an instrument whose newest vendor bar starts before 15:00 IST (`VENDOR_TAPE_LAST_BAR_FLOOR_SECS_OF_DAY_IST`), or that has no usable bar, counts like a failed fetch in the existing 5% share (`MAX_MARKER_REST_FAILURE_PERCENT`). Past the share the attempt is `incomplete`: no marker, retried, and paged by the existing `xverify_failed`. Before, half a day served for every instrument read as a complete check and released the archive |
| The one bulk candle read | the HTTP client's total timeout is built from `live_read_timeout_secs` (twice it, plus the connect). A fixed 30 s had been cutting the 60 s read short since 2026-12-06 |
| Past days (§12.15.15) | a past day starts before today's run only when its worst case ends before 09:00 IST (was 15:41), so none of its reads, vendor calls or writes can cross the open. With the shipped budget (6,120 s worst case) none fits, so past days run after the close |
| A past day that was compared | when its comparison ran and its rows landed, and only the missing historical proof (§12.15.16) kept it unrecorded, the day's refused marker is written, so the same work is not repeated on each later day of the hold window. The archive never reads that marker, so the hold is unchanged. A past day that failed for any other reason is still retried |
| Volume | `dhan_live_crossverify_daily` gains `volume_cells`, `volume_exact`, `volume_capture_p50_pct`, `volume_capture_p05_pct`, `volume_capture_min_pct` (LONG, `ALTER ADD COLUMN IF NOT EXISTS`, outside the DEDUP key), also on the "finished" log line. They were computed on every run and dropped |

**Honest limits.** The 15:00 floor is Assumed slack for a vendor still filling in its last minutes; a tape that stops between 15:00 and 15:30 is still not caught. Whether Dhan ever serves a widely cut-short tape is Unknown (none is in the live evidence). A past day whose box is stopped before the after-close pass reaches it waits for the next day, inside the hold window.

**What a PR that violates §12.15.18 looks like (REJECT):** dropping the short-tape count or moving its floor earlier; a client timeout below the live read's own; a past-day run that can cross 09:00 to 15:46; a refused marker for a past day that failed for a passing reason, or for today; reading the volume columns to change the verdict, the marker or a page without a fresh dated owner quote here first; any of them in a DEDUP key.

## §12.16 — 2026-11-13: order host TLS pre-warm, connect-only, default OFF

### §12.16.0 The verbatim owner decision (AskUserQuestion card, 2026-11-13)

> Q: "Orders are paper-only today. For when real orders start: open the connection to Dhan's order server at 9:14 AM, before the first order, so it doesn't pay a 13–22 ms handshake? Connect-only, no request sent."
> A: "Yes, connect-only (Recommended)" — "Saves 13–22 ms on the first order of the day. Sends no order and no request; the order safety locks stay."

### §12.16.1 What it is (LOCKED)

| Aspect | Locked value |
|---|---|
| Switch | `[order_runtime] prewarm_order_connection`, `#[serde(default)]` false; `config/base.toml` carries `false` |
| When | once per IST day per process, on a trading day (`TradingCalendar::is_trading_day_today`), at 09:14 IST, or at once after a later boot before 15:30 IST; never after 15:30, never on a weekend or holiday. A process restarted the same day (a crash, a systemd restart, or an emergency deploy that overrides the 09:00 to 15:45 IST deploy block) runs it once more, on purpose: its TLS session store starts empty, so without the second handshake its first order would do a full one. Nothing is persisted across processes (2026-11-13 review note: "once a day" in the summary stub means once a day per process, as §12.16.3 says) |
| What it sends | DNS lookup, one TCP connect to the REST API host on port 443, the TLS handshake, then one `close_notify` alert. **No HTTP byte and no application data inside the encryption**: the code never calls the TLS connection's plaintext writer. (With TLS 1.3 the client's encrypted Finished and its `close_notify` travel in records whose OUTER type is 23, application data; that is the record layer, not data, so a packet capture shows two such records per run. Corrected 2026-11-13 review: this row first said "no TLS application-data record", which no TLS 1.3 handshake can meet.) Pinned by `test_prewarm_once_full_handshake_sends_no_application_data` (a local server with a key generated at run time completes the handshake and counts the decrypted bytes: 0) |
| What it keeps | the server's TLS session ticket and key-group hint, in a session store shared with the order HTTP client (one base TLS config, cloned for both, so the certificate verifier is the same `Arc` and rustls accepts the ticket) |
| Order client | only with the switch on, the order HTTP client is built over that shared TLS config (the live sockets' native root store, ALPN `h2`, `http/1.1`); with the switch off it is built exactly as before |
| Logs | one `info!` per run (TCP µs, TLS µs, tickets stored); a failed run is a coded `warn!` `NET-RTT-01` `source = "order_prewarm"`. No new code, metric, alarm, filter, EMF name or page |

### §12.16.2 Honest limits

- **It does not deliver the card's 13–22 ms.** reqwest 0.13 has no public way to open a pooled connection without sending a request (its connector returns a `Conn` for an `Unnameable` URI outside code cannot build; hyper-util's pool only keeps connections a request opened), so the first order still opens its own TCP connection (about 3.5 ms) and does a TLS handshake. What the stored ticket saves is the certificate transfer and check and the server's signature (a resumed TLS 1.3 handshake is still one round trip), plus a HelloRetry round trip when the server prefers another key group. Expected saving: low single-digit ms (Assumed, not measured). Reusing a real connection needs one HTTP request, which this section does not authorize.
- DNS is warm only if the box's resolver caches (Unknown). Tickets expire or rotate on Dhan's schedule (Unknown), so an order hours after 09:14 can still get a full handshake, which is no worse than without the pre-warm.
- With the switch on, the order client verifies certificates against the native root store (the live sockets' verifier) instead of reqwest's platform verifier; Assumed equivalent on Linux.
- A local test proves the ticket path against a local server with a key generated at run time (nothing committed; `test_prewarm_once_full_handshake_sends_no_application_data`), not against Dhan's host; only the box's `tickets_stored` log line shows Dhan's server sends one. A proxy in the environment would route orders through it while the pre-warm connects direct, so the ticket would not help. Muhurat sessions are not covered.

### §12.16.3 What a PR that violates §12.16 looks like (REJECT)

- Sends any HTTP request, any application data inside the encryption (anything written through the TLS plaintext writer), or TLS 0-RTT early data from the pre-warm. (The TLS 1.3 Finished and `close_notify` records, outer type 23, are the handshake and the close, not application data.)
- Places, modifies or cancels an order, or calls any Dhan REST endpoint, under cover of the pre-warm.
- Defaults `prewarm_order_connection` to true, or sets it true in tracked config, without a fresh dated owner quote here first.
- Uses the pre-warm in place of, or to weaken, the OMS `dry_run` hardcode or the exit-order lockout.
- Runs the pre-warm on a non-trading day, after 15:30 IST, or more than once a day per process.
- Adds a page, alarm, metric filter or EMF name for it.

## §12.17 — 2026-12-24: NSE's daily F&O ban list is downloaded every session day, READ-ONLY

### §12.17.0 The owner's words

> "Even ban list check everyday" (2026-12-24; also recorded in `brutex-strategy-host-2026-10-29.md` §3.1)

> "as of now dont worry about brtuex startegy and worst case prcies and all dude i celalry told you to focus on coomon fucntionlaiites like lots greeks moneyness pcr greeks order flow data chart right dude even ban lost calendar brokerages that to oevrydya pre amrket check otself right dudwe that too for this tickvault" (2026-12-24)

Both are written here as the coordinating session passed them on. He asked for the list to be checked every day before the market; he did not name the download itself. The list has one source, NSE's own file, so checking it every day means fetching it every day. If he says no, `[fno_ban] fetch = false` stops it, and a file put on the box by hand is still read.

### §12.17.1 Why it was off, and what this changes

`[fno_ban] fetch` shipped `false` on 2026-12-24 for one stated reason: a new outside download needs a dated owner line here first. This section is that line. No network change is needed: the server's outbound rule already allows every address.

This is not a broker call and carries no market price. It is a static list of names from the exchange, the same class as the instrument files §2 keeps.

### §12.17.2 What it is (LOCKED)

| Aspect | Value |
|---|---|
| Address | `https://nsearchives.nseindia.com/archives/fo/sec_ban/fo_secban_DDMMYYYY.csv`, one small file a trade date |
| When | session days only (trading or Muhurat), from the server's start; after a good file once an hour in case NSE corrects it; after a failure 1 minute, doubling to 10 |
| Client | the hardened one the instrument files use: https only, no redirect followed, size and type checked, a time limit |
| What counts | only a complete file whose own date is today. A page, a cut file or another day's file is refused and never read as "nobody is banned" |
| Site down | today's list says it is missing and why. The last usable list is shown beside it, marked OLD with its own date, and is never used for today |
| Where shown | `/dashboard` and `/premarket` |
| Kept | the day's record, with every file word for word, copied to `instrument-snapshots/<date>/` like the other instrument files |
| Paper orders | unchanged: `block_new_entries = false` |

### §12.17.3 Honest limits

- The address has never been seen to answer our server, and the build environment cannot open it. NSE often refuses servers. If it does, the page says so every morning and nothing else changes.
- How NSE writes a day with nobody banned was not seen. A first line with no rows and no `NIL` reads as not known, never as clear.
- The record is copied on the next daily snapshot pass, not the same evening.

### §12.17.4 What a PR that violates §12.17 looks like (REJECT)

- Any other file, page or address fetched under this section, or a broker call.
- Fetching more often than the table says, or on a day with no session.
- Using an old, partial or refused list as today's, or reading "no list" as "nobody is banned".
- Turning `block_new_entries` on under this section, or letting the list touch an exit or a real order.
- A page to the phone, an alarm, a metric filter or an EMF name for it.
