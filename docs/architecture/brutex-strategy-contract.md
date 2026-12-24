# brutex strategy contract — what tickvault needs from brutex

> **Owner decisions, 29 Oct 2026 (final).** Recorded in
> `.claude/rules/project/brutex-strategy-host-2026-10-29.md`. This file is the
> technical contract both repositories build against. tickvault never writes to
> brutex or to the recipe bucket; brutex never changes tickvault.

## 1. Who does what

| Step | brutex | tickvault |
|---|---|---|
| Find and backtest strategies | ✅ only here | ❌ never |
| Approve for live | the owner | — |
| Strategy logic (candles, indicators, patterns, per-stock numbers, entry, exit, stop-loss, target) | ✅ one standalone Rust crate | ❌ none of its own |
| Publish approved versions and snapshots | ✅ `s3://tv-prod-cold/strategy-recipes/` | read only |
| Prove the live math matches the backtest | provides check files | replays them, bar by bar |
| Run it live, place orders | — | ✅ paper first, then real money |

The existing `crates/trading/src/indicator` and `crates/trading/src/strategy`
modules hold none of the owner's strategies and are never used to trade a
brutex strategy.

## 2. The strategy crate (brutex provides)

One crate, e.g. `brutex-strategy`, in the brutex repository. tickvault depends
on it as:

```toml
brutex-strategy = { git = "https://github.com/SJParthi/brutex", rev = "<full 40-char sha>" }
```

The `rev` is the exact commit that produced the approved backtest. A new
approved version moves the pin in a reviewed tickvault release; nothing moves
it automatically.

### 2.1 Hard requirements on the crate

| # | Requirement | Why |
|---|---|---|
| R1 | Pure Rust, edition 2024, builds on stable 1.95.0; no `build.rs` that runs another language, no C/C++ dependency, no proc-macro that reads files or the network | tickvault's Rust-only lock and cargo-deny |
| R2 | Every dependency pinned exactly (`=x.y.z`) and drawn from crates.io only; no further git dependencies | tickvault's version-pinning rule |
| R3 | Deterministic: the same inputs give bit-identical outputs on x86-64 and aarch64 (Graviton). No `f64::mul_add`/FMA, no platform `libm` transcendental functions (use a pure-Rust libm), no `HashMap` iteration order in results, no time, no randomness | the replay match runs on the Graviton server against check files made on the backtest machine |
| R4 | No I/O, no logging requirement, no threads, no locks, no blocking, no `async` | it runs inside tickvault's hot path |
| R5 | No allocation per tick or per bar after `new()`; all state sized at construction from the settings and instrument count | tickvault's zero-allocation rule (DHAT-tested) |
| R6 | O(1) per tick and per bar in the number of instruments; p99 under 1 µs per tick on one core | the owner's latency target |
| R7 | No panics on any input (NaN, zero, negative, out-of-order or duplicate timestamps, a bar with volume 0); errors are returned values | tickvault denies `unwrap`/`expect` and cannot crash mid-session |
| R8 | Instruments are always `(security_id: u64, exchange_segment: u8)`, never the id alone | tickvault's I-P1-11 uniqueness rule |
| R9 | Each approved commit is tagged `strategy/<name>/v<N>` and is never deleted, rebased or force-pushed | a pinned `rev` that disappears breaks the build (happened 2026-08-07) |
| R10 | `cargo test` in brutex replays the published check files through the crate and matches them exactly | the same proof tickvault runs |

### 2.2 The API tickvault codes against

tickvault's side is the trait `StrategyEngine` in
`crates/trading/src/brutex_host/engine.rs`. An adapter maps the brutex crate's
API onto it, so the shape below is what tickvault needs, not a demand on names:

```rust
pub trait StrategyEngine {
    /// Called once, before `configure`: strike, call or put, expiry, lot, days
    /// left and underlying of every contract in the universe. Optional.
    fn load_contracts(&mut self, sheet: &[ContractFacts]) -> Result<(), Refusal>;
    /// Called once, before the open. Sizes all state. May allocate.
    fn configure(&mut self, recipe: &Recipe, params: &ParamSnapshot,
                 universe: &[InstrumentKey]) -> Result<(), EngineError>;
    /// One live tick. Hot path: no allocation, no I/O, O(1).
    fn on_tick(&mut self, tick: &TickInput, out: &mut IntentSink);
    /// One closed candle (replay and candle-driven strategies). Same rules.
    fn on_bar(&mut self, bar: &BarInput, out: &mut IntentSink);
    /// What really happened to one earlier intent. Optional: the default does
    /// nothing. Same rules as on_bar; it cannot ask for an order.
    fn on_order_update(&mut self, notice: &OrderNotice) {}
    /// Indicator values for the last bar of an instrument, for the replay check.
    fn bar_values(&self, key: InstrumentKey, out: &mut ValueRow);
}
```

Three more calls have defaults, so an adapter without them still builds, but
then its strategy never gets a green light:

```rust
    /// Every reading the rules use for this instrument and timeframe is usable.
    fn ready(&self, key: InstrumentKey, timeframe: u8) -> Readiness; // default Unknown = no
    /// The history candles that follow are of this day; `regular` is false for
    /// a special session, which must not become the "previous day".
    fn on_history_day(&mut self, ist_day: i64, regular: bool);
    /// History ended. All its orders were thrown away: hold no position and no
    /// open order, keep the indicator state.
    fn on_history_end(&mut self);
```

### 2.3 Warm-up before 09:00

`configure` CLEARS all state. History is fed after the last `configure`, through
the same `on_bar`, with every order thrown away; nothing configures the engine
again that day unless the load is refused (then it is configured afresh and
stays cold). tickvault does this only with `[live_fill] require_warm_history`
on (off by default). It then:

1. reads `history_needed` from the recipe. Absent = unknown = no entries;
2. reads the newest needed sessions strictly before today from its own stored
   one-minute candles (this box, else the archived copy), oldest first, and
   folds them on the same grid as the live candles;
3. refuses the whole load on a held day, a day outside the trading calendar, a
   day it cannot read, a special session to `feed` with no stored candle
   between 09:15 and 15:30, or 09:00 passing;
4. leaves one instrument cold on a missing session, more missing minutes than
   the recipe allows, a damaged candle, or too few candles;
5. asks `ready` after the load and after every closed candle. A new entry needs
   a green light for every timeframe of that instrument (`not_warm` otherwise).
   Exits always pass.

With `[live_fill] refuse_dirty_indicator_state` on, a new entry is also refused
(`indicator_state_dirty`) for the rest of the day once a candle built from
missing or late ticks reached the engine.

A new entry in an option is also refused (`option_price_not_updating`) while
that option's price is not updating: no packet of it for more than 5 s, or not
yet 10 s of packets with no longer silence (`[live_fill] option_entry_*`, always
on, paper only). Dhan streams only about 560 to 700 options that quickly, and
which ones changes at each clock minute, so a strategy that buys other options
is refused nearly every time. Exits always pass.

Each order is judged on its own contract. When a strategy sends several entries
on one candle (a sold option and its bought hedge), one can be refused while the
others go out. tickvault does not cancel or close the others: the strategy must
do that itself, and it hears of the refusal through `on_order_update` only while
`[strategy_books]` is on.

What each load did is written to `data/strategy-warmup/warmup-<day>-<time>.json`.

**Known differences from the backtest:** the history is Dhan-built, the backtest
used another vendor; no split or bonus adjustment is made (the largest jump
between sessions is written per instrument); a recipe needing more sessions than
tickvault has stored stays cold.

**Inputs tickvault can supply live:**

| Field | Type | Notes |
|---|---|---|
| `security_id` | `u64` | with `exchange_segment` always |
| `exchange_segment` | `u8` | Dhan segment code (0 IDX_I, 1 NSE_EQ, 2 NSE_FNO, …) |
| `exchange_time_ist_secs` | `u32` | the exchange's last-trade time, IST seconds (whole seconds is what Dhan sends) |
| `receipt_ns` | `i64` | when tickvault received it |
| `ltp` | `f64` | from Dhan's f32, cleaned to 2 decimals the way tickvault stores it |
| `cumulative_volume` | `u64` | day volume |
| `ltq`, `atp`, `oi`, day `open/high/low/close` | optional | present on Quote/Full packets |
| `best_bid`, `best_ask` | optional price and quantity | the packet's best quote; `None` when that side is empty or the packet had no book |
| `open_interest` | optional | always `None` today (the live tap does not carry it); a strategy that needs it must refuse, never read 0 |
| contract sheet | `ContractFacts` rows | from Dhan's morning contract file: underlying, kind, call/put, strike (paise), expiry, lot, sessions left (0 on the expiry day, `None` when the holiday calendar ends first), weekly or monthly. The check-file replay supplies none |
| closed candles | `BarInput` | tickvault's own fold, timeframes 1s 1m 3m 5m 10m 15m 30m 60m, sessions from 09:15 IST |

**Session bells (built 2026-12-24, OFF: `[live_fill] session_bells = false`).**
A recipe with a `session` block (§3.1) also gets two calls. Both have an empty
default, so a crate that does not need them changes nothing:

```rust
/// Every instrument's candle for one candle time has been handed over.
fn on_candle_end(&mut self, end: &CandleEnd, out: &mut IntentSink) {}
/// Once a second, 09:15:01 to 15:30:00, traded or not. Exits only.
fn on_clock(&mut self, now_ist_secs: i64, out: &mut IntentSink) {}
```

| Point | Meaning |
|---|---|
| Candle time | `BarInput.open_ist_secs`, the check files' `ts_ist` and an intent's `at_ist_secs` are always the candle's START. Its end, the decision time, is `CandleEnd.end_ist_secs` |
| Grid | every size is cut from 09:15:00: a 60 minute candle is 09:15-10:15. Without the block candles are cut from midnight, and 2, 4, 10, 30 and 60 minutes are refused |
| When it rings | after the last candle of that time and size, once per candle time, traded or not; sizes ending together ring in `timeframes` order |
| Coverage | instruments expected, candles handed over, unheard today, heard late, day volume unknown, late prints, and whether a gap touched the candle. Under `min_coverage_bps`, tickvault refuses the ENTRIES of that ring; exits still go out |
| Cost | `on_candle_end` may be O(instruments). **This is an exception to R6 the owner has not approved yet** |
| Clock | the wall clock, 1 s behind it. After a stall only the newest second is sent, so compare with `>=`, never `==`. While the feed is late, candles before that second can still follow. An entry asked for from `on_clock` is refused |
| 1 s candles | a recipe that uses them must list `1s` first in `timeframes` |

**Outputs tickvault needs:** `OrderIntent` written into a fixed-capacity
`IntentSink` (no allocation): instrument, side, quantity in lots, entry type
(market/limit + price), **stop-loss price**, **target price**, optional trailing
step, a strategy-assigned intent id (u64, unique per day) and the bar/tick time
it fired on. tickvault applies its own risk checks and order rules after this.

**An order for an option (2026-12-24, switched off).** The strategy may name
the contract by a RULE instead of by its id:
`IntentSink::push_by_rule(intent, rule)`, where `intent.key` is the underlying
whose bar gave the signal. The strategy still decides which rule, and when;
tickvault only looks the rule up in the day's list of real strikes, or refuses
by name (`crates/trading/src/brutex_host/strike_rule.rs`).

| Rule text | Means |
|---|---|
| `CE ATM`, `PE ITM-1`, `CE OTM+2` | listed strikes from the money, at most 25; a spot exactly halfway takes the higher strike |
| `CE PREMIUM 5000 MISS 500` | the call priced nearest 5000 paise, at most 500 away (the ask when buying, the bid when selling) |
| `CE DELTA ...` | refused: tickvault has no live Greeks |

- The expiry is always the one tickvault streams for that underlying.
- An exit with the same underlying and rule closes what that rule opened. It is
  never looked up again, and no switch, limit or list can refuse it.
- One contract belongs to one rule at a time. A rule that names a contract
  already held for another rule, or bought by its id, is refused
  (`contract_open_elsewhere`).
- For NIFTY and BANKNIFTY the answer must also equal the fixed-grid sum
  (`costs::strike`), otherwise it is refused. SENSEX has a grid too, but
  tickvault streams no BSE options, so a rule on it is refused.
- The chain must listen to every contract a rule can name, so the recipe's
  instruments (or `universe.json`) list the underlying and those options.
- Needed before use: the owner's yes that the lookup may live in tickvault, and
  brutex's yes to the premium rule's tie (higher strike) and limits.

**The answer to an order (added 24 Dec 2026, paper only, off by default).**
While `[strategy_books]` is on, tickvault calls `on_order_update` once per
intent, with what was really booked, never with an estimate:

| Field | Meaning |
|---|---|
| `strategy` | tickvault's slot for the strategy (0 when one runs); the crate may ignore it |
| `intent_id`, `key`, `exit`, `side` | the intent this answers |
| `outcome` | `Filled`, `PartFilled` (the rest was cancelled), `NotFilled`, `Refused` (nothing changed) |
| `asked_lots`, `filled_lots`, `net_lots` | lots sent, lots booked, signed lots this strategy now holds in the contract |
| `avg_price_paise` | average price per share of the booked lots; empty when nothing was booked |
| `at_ist_ns` | when tickvault learned it |

It is one call after the fill window, with the average over the window, not one
call per part: a stop measured from the first fill price or from the running
average while the order is filling (brutex `xrule.rs` `pieces`) cannot be
rebuilt from it. Three cases get no answer: a restart before it, a day change,
or a lost report (logged). brutex still has to agree this call and add it to
the check files, so that a replay proves the same behaviour. If tickvault's
paper book lost a position in a restart, the exit is answered `Refused` with
`net_lots` 0: nothing was closed, and nothing is held.

**Open question for the owner:** live input = tickvault's own candles, or raw
ticks into the crate's own candle builder? The trait carries both; the replay
check uses bars. Recommended: bars from tickvault's fold (already
cross-checked against Dhan's minute tape daily) for candle strategies, ticks
only for strategies that need them.

## 3. The published files (brutex provides)

```
s3://tv-prod-cold/strategy-recipes/<name>/
  v<N>/                         the approved METHOD; never overwritten
    recipe.json
    check_candles.csv           the candles used in the backtest run
    check_values.csv            every indicator value, every bar
    check_signals.csv           every buy/sell/exit signal, every bar
    manifest.json               sha256 + byte size of every file in this folder
    params/<YYYY-MM-DD>/        PARAMETER snapshot (dynamic strategies)
      params.json, check_candles.csv, check_values.csv, check_signals.csv,
      gates.json, manifest.json
  universe/<YYYY-MM-DD>/        UNIVERSE snapshot: that day's F&O list
    universe.json, manifest.json
```

Check files are plain `.csv` under exactly the names above. A compressed
`.csv.gz` is not read: the folder is refused because `check_candles.csv` (or
the other two) is not listed in the manifest. *(Corrected 2026-12-24: this
line used to allow `.csv.gz`, which the loader never read.)*

### 3.1 `recipe.json` (schema `tickvault-strategy-recipe/1`)

```json
{
  "schema": "tickvault-strategy-recipe/1",
  "name": "orb_fno_v",
  "version": 3,
  "status": "approved",
  "approved_by": "Parthiban",
  "approved_at_ist": "2026-11-02T18:05:00+05:30",
  "brutex_commit": "<40-char sha>",
  "crate": "brutex-strategy",
  "crate_version": "0.4.0",
  "dynamic": true,
  "instruments": [ { "security_id": 2885, "exchange_segment": 1 } ],
  "timeframes": ["1m", "5m"],
  "settings": { "...": "strategy-specific, passed to the crate unchanged" },
  "entry": "...", "exit": "...", "stop_loss": "...", "target": "...",
  "backtest": { "from": "2018-09-03", "to": "2026-10-28", "trades": 1234,
                "win_rate": 0.51, "net_pnl": 0.0, "max_drawdown": 0.0,
                "data_source": "zerodha-1m+gdfl-ticks" },
  "sanity_limits": { "max_param_change_fraction": 0.5 },
  "history_needed": {
    "max_missing_minutes_per_session": 5,
    "special_sessions": "skip",
    "timeframes": [ { "timeframe": "1m", "bars": 891, "sessions": 20 },
                    { "timeframe": "5m", "bars": 891, "sessions": 20 } ]
  }
}
```

Optional `session` block, for a strategy that ranks its list at candle ends or
closes at a fixed time (see "Session bells" in §2.2). An unknown field, or a
time that is not `HH:MM:SS`, refuses the recipe. tickvault has no default for
any of it; the times below are brutex's own (`spikefade` `cal.rs`), and
`min_coverage_bps` is an example, to be chosen by the owner:

```json
"session": { "open": "09:15:00", "close": "15:30:00",
             "last_own_order": "15:08:00", "square_off": "15:10:00",
             "last_candle": "drop", "min_coverage_bps": 9500 }
```

`last_candle` is `keep_short` (a last candle cut at 15:30:00 is handed over) or
`drop` (it is not). `open` and `close` must be the values shown.

`history_needed` (numbers above are examples): one row per recipe timeframe,
closed candles AND completed regular sessions before today; `0, 0` = needs
nothing. `special_sessions` is `skip` or `feed` (Muhurat candles), whatever the
backtest did. No field has a default; the block itself may be absent, which
means unknown.

`instruments` is empty for a dynamic strategy (the universe snapshot supplies
it). `entry/exit/stop_loss/target` are human-readable descriptions; the crate
holds the logic.

**`settings.live_exits` (proposed 2026-12-24, read only by the paper chain's
exit watch, which is OFF).** An optional list of at most 8 exit rules tickvault
steps each traded second, beside the stop and target prices on the
`OrderIntent`. Prices in whole paise from the entry's average fill, times in
seconds from the entry's first fill second. An unknown rule or field refuses
the recipe. One difference: brutex's engine sends no own exit order from 15:08
to 15:10 and leaves it to the square-off; tickvault sends it at once.

| `rule` | Fields | brutex `XRule` |
|---|---|---|
| `stop` / `stop_at` | `distance_paise` / `level_paise` | `Stop` / `StopAt` |
| `target` / `target_at` | `distance_paise` / `level_paise` | `Target` / `TargetAt` |
| `trail` | `activate_paise`, `distance_paise` | `Trail` |
| `trail_pct` | `activate_paise`, `give_back_bps` | `TrailPct` |
| `breakeven` | `activate_paise`, `offset_paise` | `ArmedStop` |
| `timed_stop` | `after_secs`, `offset_paise` | `TimedStop` |
| `go_positive` / `time_exit` | `after_secs` | `GoPositive` / `TimeExit` |

### 3.2 `manifest.json`

```json
{ "schema": "tickvault-strategy-manifest/1",
  "files": [ { "name": "recipe.json", "sha256": "<64 hex>", "bytes": 1834 } ] }
```

Every file in the folder except `manifest.json` itself is listed; a listed file
that is missing, an unlisted extra file, a wrong size or a wrong hash refuses
the whole folder.

### 3.3 Check files (CSV, header row, comma, no quotes, `.` decimal)

- `check_candles.csv`: `ts_ist,security_id,exchange_segment,timeframe,open,high,low,close,volume`
- `check_values.csv`: `ts_ist,security_id,exchange_segment,timeframe,<value columns…>` (one column per indicator value the crate exposes, names fixed by the recipe version)
- `check_signals.csv`: `ts_ist,security_id,exchange_segment,timeframe,signal,side,qty_lots,entry_price,stop_loss,target`
  (`signal` ∈ `none,entry,exit`), plus an optional last column `contract_rule`
  for a signal that names its contract by rule. Exactly one row per bar, so at
  most one signal per bar: a strategy that exits and re-enters on the same bar
  gives two and the replay refuses it.
- `check_strikes.csv` (needed when any signal carries a `contract_rule`):
  `underlying,spot_paise,side,rule,strikes_paise,quotes_paise,expected`.
  Strikes are separated by `|`; `C` or `P` after a strike means it is listed for
  that side only; quotes are `bid:ask` or `-` per strike, empty for a rule that
  needs none; `expected` is the strike in paise or the name of the refusal.
  Include halfway prices, exact strikes and missing strikes. The first case
  answered differently refuses the version.

`ts_ist` is `YYYY-MM-DDTHH:MM:SS` in IST (bar open time). Floats are compared
bit for bit after parsing the text with Rust's `str::parse::<f64>`, so brutex
must print them with Rust's shortest round-trip format (`{}` on f64).

With a `session` block, `check_candles.csv` is ordered by candle END, then by
the recipe's `timeframes` order, then by `(security_id, exchange_segment)`, and
every candle starts on the 09:15:00 grid. The replay rings `on_candle_end` as
the live chain does; a signal decided there sits on the row of its own
instrument's candle of that time and size. The files carry no coverage (the
replay reads it as whole) and no clock rows (`on_clock` is not replayed).

### 3.4 Snapshots

- `params/<date>/gates.json`: the Winner Gate result on the newest walk-forward
  window (`passed`, window dates, metric values) and the snapshot's numbers.
- `universe/<date>/universe.json`: `{ "date": "...", "instruments": [ {security_id, exchange_segment} ] }`.

A snapshot dated after the trading day is ignored; the newest snapshot dated on
or before the trading day that passes every gate is used.

## 4. What tickvault checks before using anything

1. Pick the newest `v<N>` with `status: approved`; a gap (v2 missing between v1
   and v3) is allowed but logged; a version whose recipe `version` field differs
   from its folder name is refused.
2. Verify the manifest (hashes, sizes, no missing, no extra files).
3. The recipe's `brutex_commit` must equal the commit tickvault is built
   against; otherwise refused (a new version needs a tickvault release).
4. Snapshot gates: `gates.json.passed`, sanity limits against the previous
   snapshot, universe not empty and every instrument known to tickvault.
   (Recorded 2026-12-24, what the code does today: the sanity check refuses a
   snapshot whose parameter NAMES differ from the previous one, and any move
   away from exactly 0. So `params.json` must not hold one name per stock:
   the first F&O list change would refuse the whole snapshot. Allowing
   per-stock numbers needs an owner decision on the rule.)
5. Replay: feed `check_candles` through the pinned crate; compare every value
   and every signal bar by bar; the first difference (file, row, bar time,
   instrument, field, expected, got) refuses it.
6. Switch only before the open (before 09:00 IST); never mid-session. On any
   refusal the previous accepted version and snapshot stay live and the owner
   is alerted once.
7. Every load, refusal and swap is written to the audit log.

## 5. Read access to brutex on every build machine (decision 2)

tickvault can trade a strategy only if every machine that builds it can read
`github.com/SJParthi/brutex`. Read-only, never committed:

| Machine | How it reads brutex | Status (29 Oct 2026) |
|---|---|---|
| Claude cloud build machine | the session's git proxy | ✅ Verified: `git ls-remote https://github.com/SJParthi/brutex` listed `HEAD 4bbd37df…` and the branches, exit 0 |
| Owner's Mac | a fine-grained GitHub token, **read-only on SJParthi/brutex only** (Contents: Read), in the macOS keychain (`git credential-osxkeychain`) | ⏳ owner sets up |
| GitHub Actions CI | a deploy key on SJParthi/brutex with **write access unchecked**; its private half stored as the Actions secret `BRUTEX_READ_DEPLOY_KEY`; CI loads it into `ssh-agent` and sets `CARGO_NET_GIT_FETCH_WITH_CLI=true` with `url."ssh://git@github.com/SJParthi/brutex".insteadOf=https://github.com/SJParthi/brutex` | ⏳ owner adds the key and secret; the workflow step lands with the first dependency PR |
| AWS (the box only runs the binary; it builds nothing) | nothing needed today; if a build ever runs there, the same read-only key from SSM `/tickvault/<env>/brutex/read-deploy-key` | not needed |

The check every machine runs (harmless, read-only):

```
git ls-remote https://github.com/SJParthi/brutex HEAD
```

A machine that cannot read brutex cannot build tickvault with a strategy, so
it cannot trade one. That is intended: no access means no trading, never a
silent fallback.
